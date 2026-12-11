//! Live writes while a `building` generation is recorded beside the `active`
//! one: the indexer fans each write out to both, splits a row whose targets
//! diverge, and never lets a failing, settling or missing `building` index
//! hold up indexing into `active`.
//!
//! Run locally with `just test-search`, or through `scripts/postgres-test-run.sh
//! -p buzz-search --tests` with OpenSearch at `BUZZ_TEST_OPENSEARCH_URL`
//! (default `http://localhost:9200`; `docker compose --profile search up -d opensearch`).

// Test code may use the production bans in clippy.toml.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

mod opensearch_support;
#[allow(unused_macros, unused_imports)]
mod search_suite;

use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::{search_outbox, Db, Scope};
use buzz_search::indexer::Indexer;
use buzz_search::opensearch::{OpenSearchConfig, SearchIndex};
use buzz_search::SearchService;
use nostr::Keys;
use uuid::Uuid;

use opensearch_support::{find, message, opensearch_url, raw_exists, sync_db, unsupported_version};

/// Per-alias fault injection for fan-out tests.
#[derive(Clone)]
enum AliasFault {
    Pass,
    /// Return a per-item 503 transient failure for every item in the bulk request.
    TransientItemFailure(String),
    /// Return a per-item 400 mapper_parsing_exception for every item in the bulk request.
    RejectItems(String),
    /// Return a whole-request HTTP error status (e.g. 400 or 503) for the bulk call.
    WholeRequestStatus(u16),
}

type BulkGate = std::sync::Arc<
    tokio::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
>;

async fn start_alias_proxy(
    upstream: String,
    faults: std::sync::Arc<tokio::sync::Mutex<std::collections::HashMap<String, AliasFault>>>,
    on_bulk: Option<BulkGate>,
) -> (String, tokio::task::JoinHandle<()>) {
    let client = reqwest::Client::new();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let upstream = upstream.clone();
        let faults = std::sync::Arc::clone(&faults);
        let on_bulk = on_bulk.clone();
        let client = client.clone();
        async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX)
                .await
                .expect("request body");
            let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
            if parts.uri.path().ends_with("/_bulk") {
                if let Some(gate) = on_bulk {
                    if let Some((arrived, release)) = gate.lock().await.take() {
                        let _ = arrived.send(());
                        let _ = release.await;
                    }
                }
                let text = std::str::from_utf8(&body).expect("utf8 bulk body");
                let alias = text
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .and_then(|v| {
                        v.get("index")
                            .or_else(|| v.get("delete"))
                            .and_then(|m| m.get("_index"))
                            .and_then(|s| s.as_str())
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                let fault = faults
                    .lock()
                    .await
                    .get(&alias)
                    .cloned()
                    .unwrap_or(AliasFault::Pass);
                match fault {
                    AliasFault::Pass => {}
                    AliasFault::WholeRequestStatus(code) => {
                        let status = axum::http::StatusCode::from_u16(code)
                            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
                        return axum::response::Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                serde_json::json!({
                                    "error": { "type": "injected_fault", "reason": "fault" },
                                    "status": code,
                                })
                                .to_string(),
                            ))
                            .expect("response");
                    }
                    AliasFault::TransientItemFailure(_) | AliasFault::RejectItems(_) => {
                        let (index_name, status, err_type) = match fault {
                            AliasFault::TransientItemFailure(idx) => {
                                (idx, 503, "service_unavailable")
                            }
                            AliasFault::RejectItems(idx) => (idx, 400, "mapper_parsing_exception"),
                            AliasFault::Pass | AliasFault::WholeRequestStatus(_) => unreachable!(),
                        };
                        // Parse NDJSON action lines to synthesize matching per-item errors.
                        let mut items = Vec::new();
                        let mut lines = text.lines();
                        while let Some(action_line) = lines.next() {
                            if action_line.trim().is_empty() {
                                continue;
                            }
                            let action: serde_json::Value =
                                serde_json::from_str(action_line).expect("bulk action");
                            let (op, meta) = if let Some(m) = action.get("index") {
                                let _doc_line = lines.next();
                                ("index", m)
                            } else if let Some(m) = action.get("delete") {
                                ("delete", m)
                            } else {
                                continue;
                            };
                            let id = meta["_id"].as_str().unwrap_or("");
                            items.push(serde_json::json!({
                                op: {
                                    "_index": index_name,
                                    "_id": id,
                                    "status": status,
                                    "error": {
                                        "type": err_type,
                                        "reason": "injected test fault"
                                    }
                                }
                            }));
                        }
                        let resp = serde_json::json!({
                            "took": 1,
                            "errors": true,
                            "items": items,
                        });
                        return axum::response::Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(resp.to_string()))
                            .expect("fault response");
                    }
                }
            }
            let mut forward = client
                .request(parts.method, format!("{upstream}{path}"))
                .body(body);
            if let Some(ct) = parts.headers.get("content-type") {
                forward = forward.header("content-type", ct);
            }
            let response = forward.send().await.expect("forward to OpenSearch");
            let status = response.status();
            let ct = response.headers().get("content-type").cloned();
            let bytes = response.bytes().await.expect("upstream bytes");
            let mut builder = axum::response::Response::builder().status(status);
            if let Some(ct) = ct {
                builder = builder.header("content-type", ct);
            }
            builder
                .body(axum::body::Body::from(bytes))
                .expect("forwarded response")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind alias proxy");
    let addr = listener.local_addr().expect("proxy addr");
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve alias proxy");
    });
    (format!("http://{addr}"), handle)
}

async fn outbox_rows_for_event(
    pool: &sqlx::PgPool,
    community: CommunityId,
    event_id: &[u8; 32],
) -> Vec<(Option<i64>, bool)> {
    sqlx::query_as(
        "SELECT generation, parked_at IS NOT NULL \
         FROM search_outbox \
         WHERE community_id = $1 AND event_id = $2 \
         ORDER BY generation NULLS FIRST, parked_at IS NOT NULL",
    )
    .bind(community.as_uuid())
    .bind(event_id.as_slice())
    .fetch_all(pool)
    .await
    .expect("read outbox rows")
}

/// With an `active` and a `building` generation recorded, `Indexer::run`
/// creates the `building` index, fans out `NULL` live writes to both indexes,
/// writes generation-tagged rows only to their target, and drops rows tagged
/// with a retired generation without writing them.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn dual_write_fans_out_null_rows_to_active_and_building_and_drops_retired() {
    let db = sync_db().await;
    let url = opensearch_url();
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "dualwrite.example").await;
    let keys = Keys::generate();

    // Seed gen 1 (retired), gen 2 (active, created), gen 3 (building, not yet created).
    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    let g3 = base.generation_names(3);

    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at, retired_at) \
         VALUES \
             (1, $1, $2, $7, 'retired', now(), now()), \
             (2, $3, $4, $7, 'active', now(), NULL), \
             (3, $5, $6, $7, 'building', NULL, NULL)",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(&g3.index_name)
    .bind(&g3.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed generations");

    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get gen 2")
        .expect("gen 2");
    let idx2 = base.at(&gen2);
    idx2.ensure().await.expect("create gen 2");

    // Mark gen 2 backfill complete so the test focuses on outbox fan-out.
    sqlx::query(
        "INSERT INTO search_backfill (community_id, enqueued, completed_at, generation) \
         VALUES ($1, 0, now(), 2)",
    )
    .bind(community.as_uuid())
    .execute(db.pool())
    .await
    .expect("mark backfill complete");

    let live_msg = message(&keys, "dualwritealpha");
    db.insert_event(Scope::Home(community), &live_msg)
        .await
        .expect("insert live message");

    // A row tagged with retired gen 1 (never written to OpenSearch).
    let retired_msg = message(&keys, "retiredonlyword");
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation) \
         VALUES ($1, $2, now(), 1)",
    )
    .bind(community.as_uuid())
    .bind(retired_msg.id.as_bytes().as_slice())
    .execute(db.pool())
    .await
    .expect("insert retired outbox row");

    // Run the indexer loop briefly so `prepare()` creates gen 3 and drains the outbox.
    let indexer = Indexer::new(db.clone(), base.clone()).with_new_index_settle(Duration::ZERO);
    let task = tokio::spawn(indexer.run());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let depth = search_outbox::depth(db.pool()).await.expect("depth");
            let gen3 = db
                .search_index_store()
                .get(3)
                .await
                .expect("get gen 3")
                .expect("gen 3");
            if depth == 0 && gen3.created_age.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("indexer created gen 3 and drained outbox");
    task.abort();

    let gen3 = db
        .search_index_store()
        .get(3)
        .await
        .expect("get gen 3")
        .expect("gen 3");
    let idx3 = base.at(&gen3);
    idx2.refresh().await.expect("refresh gen 2");
    idx3.refresh().await.expect("refresh gen 3");

    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );
    let svc3 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx3.clone(),
    );
    assert_eq!(
        find(&svc2, community, "dualwritealpha").await,
        vec![*live_msg.id.as_bytes()]
    );
    assert_eq!(
        find(&svc3, community, "dualwritealpha").await,
        vec![*live_msg.id.as_bytes()]
    );
    assert!(find(&svc2, community, "retiredonlyword").await.is_empty());
    assert!(find(&svc3, community, "retiredonlyword").await.is_empty());

    // Now insert a row tagged ONLY for gen 3 (building) and drain: only gen 3 gets it.
    let gen3_only = message(&keys, "buildingonlytoken");
    db.insert_event(Scope::Home(community), &gen3_only)
        .await
        .expect("insert gen3_only event");
    // Narrow its outbox row to generation 3 before draining.
    sqlx::query(
        "UPDATE search_outbox SET generation = 3 \
         WHERE community_id = $1 AND event_id = $2",
    )
    .bind(community.as_uuid())
    .bind(gen3_only.id.as_bytes().as_slice())
    .execute(db.pool())
    .await
    .expect("tag row for gen 3");

    Indexer::new(db.clone(), base.clone())
        .drain()
        .await
        .expect("drain gen3_only");
    idx2.refresh().await.expect("refresh gen 2");
    idx3.refresh().await.expect("refresh gen 3");
    assert!(find(&svc2, community, "buildingonlytoken").await.is_empty());
    assert_eq!(
        find(&svc3, community, "buildingonlytoken").await,
        vec![*gen3_only.id.as_bytes()]
    );

    idx2.delete().await.expect("delete gen 2");
    idx3.delete().await.expect("delete gen 3");
}

/// Every divergence case through the real `Indexer` + per-alias fault proxy:
/// 1. active ok + building transient failure -> narrowed to building (unparked), then recovers
/// 2. active ok + building rejected -> narrowed to building (parked)
/// 3. active rejected + building transient failure -> split into (active, parked) + (building, unparked)
/// 4. both rejected -> single (NULL, parked) row
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn fan_out_divergence_cases_split_and_recover_through_indexer() {
    let db = sync_db().await;
    let upstream = opensearch_url();
    let faults = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (proxy_url, proxy_task) =
        start_alias_proxy(upstream, std::sync::Arc::clone(&faults), None).await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url: proxy_url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "diverge.example").await;
    let keys = Keys::generate();

    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES \
             (1, $1, $2, $5, 'active', now()), \
             (2, $3, $4, $5, 'building', now())",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed generations");

    let gen1 = db
        .search_index_store()
        .get(1)
        .await
        .expect("get 1")
        .expect("gen 1");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get 2")
        .expect("gen 2");
    let idx1 = base.at(&gen1);
    let idx2 = base.at(&gen2);
    idx1.ensure().await.expect("create gen 1");
    idx2.ensure().await.expect("create gen 2");

    let indexer = Indexer::new(db.clone(), base.clone());
    let svc1 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx1.clone(),
    );
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );

    // Case 1: active ok + building transient failure.
    let m1 = message(&keys, "caseoneword");
    db.insert_event(Scope::Home(community), &m1)
        .await
        .expect("insert m1");
    faults.lock().await.insert(
        g2.write_alias.clone(),
        AliasFault::TransientItemFailure(g2.index_name.clone()),
    );
    let report = indexer
        .drain()
        .await
        .expect("building transient failure must not fail active drain");
    assert_eq!(report.failed, 1);
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m1.id.as_bytes()).await,
        vec![(Some(2), false)]
    );
    idx1.refresh().await.expect("refresh 1");
    idx2.refresh().await.expect("refresh 2");
    assert_eq!(
        find(&svc1, community, "caseoneword").await,
        vec![*m1.id.as_bytes()]
    );
    assert!(find(&svc2, community, "caseoneword").await.is_empty());

    // Clear fault: next drain writes only to building and completes the row.
    faults.lock().await.clear();
    indexer.drain().await.expect("recover case 1");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m1.id.as_bytes()).await,
        vec![]
    );
    idx2.refresh().await.expect("refresh 2");
    assert_eq!(
        find(&svc2, community, "caseoneword").await,
        vec![*m1.id.as_bytes()]
    );

    // Case 2: active ok + building rejected.
    let m2 = message(&keys, "casetwoword");
    db.insert_event(Scope::Home(community), &m2)
        .await
        .expect("insert m2");
    faults.lock().await.insert(
        g2.write_alias.clone(),
        AliasFault::RejectItems(g2.index_name.clone()),
    );
    indexer.drain().await.expect("drain case 2");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m2.id.as_bytes()).await,
        vec![(Some(2), true)]
    );
    idx1.refresh().await.expect("refresh 1");
    assert_eq!(
        find(&svc1, community, "casetwoword").await,
        vec![*m2.id.as_bytes()]
    );

    // Case 3: active rejected + building transient failure.
    let m3 = message(&keys, "casethreeword");
    db.insert_event(Scope::Home(community), &m3)
        .await
        .expect("insert m3");
    {
        let mut f = faults.lock().await;
        f.clear();
        f.insert(
            g1.write_alias.clone(),
            AliasFault::RejectItems(g1.index_name.clone()),
        );
        f.insert(
            g2.write_alias.clone(),
            AliasFault::TransientItemFailure(g2.index_name.clone()),
        );
    }
    let report = indexer
        .drain()
        .await
        .expect("building transient failure must not fail active drain");
    assert_eq!(report.failed, 1);
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m3.id.as_bytes()).await,
        vec![(Some(1), true), (Some(2), false)]
    );

    // Clear faults: next drain delivers m3 to building while gen 1 stays parked.
    faults.lock().await.clear();
    indexer.drain().await.expect("recover building for case 3");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m3.id.as_bytes()).await,
        vec![(Some(1), true)]
    );
    idx2.refresh().await.expect("refresh 2");
    assert_eq!(
        find(&svc2, community, "casethreeword").await,
        vec![*m3.id.as_bytes()]
    );

    // Case 4: both rejected.
    let m4 = message(&keys, "casefourword");
    db.insert_event(Scope::Home(community), &m4)
        .await
        .expect("insert m4");
    {
        let mut f = faults.lock().await;
        f.insert(
            g1.write_alias.clone(),
            AliasFault::RejectItems(g1.index_name.clone()),
        );
        f.insert(
            g2.write_alias.clone(),
            AliasFault::RejectItems(g2.index_name.clone()),
        );
    }
    indexer.drain().await.expect("drain case 4");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m4.id.as_bytes()).await,
        vec![(None, true)]
    );

    idx1.delete().await.expect("delete gen 1");
    idx2.delete().await.expect("delete gen 2");
    proxy_task.abort();
}

/// When a `building` generation becomes writable between claim and completion,
/// `complete_for_generations` narrows the `NULL` row to it instead of deleting
/// it, and the next drain delivers the document to the new generation.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn generation_becoming_writable_mid_batch_receives_the_row_through_indexer() {
    let db = sync_db().await;
    let upstream = opensearch_url();
    let faults = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let gate = std::sync::Arc::new(tokio::sync::Mutex::new(Some((arrived_tx, release_rx))));
    let (proxy_url, proxy_task) = start_alias_proxy(upstream, faults, Some(gate)).await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url: proxy_url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "midflight.example").await;

    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES (1, $1, $2, $3, 'active', now())",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed gen 1");
    let gen1 = db
        .search_index_store()
        .get(1)
        .await
        .expect("get 1")
        .expect("gen 1");
    let idx1 = base.at(&gen1);
    idx1.ensure().await.expect("create gen 1");

    let msg = message(&Keys::generate(), "midflighttoken");
    db.insert_event(Scope::Home(community), &msg)
        .await
        .expect("insert msg");

    let indexer = Indexer::new(db.clone(), base.clone());
    let drain_task = tokio::spawn({
        let indexer = indexer.clone();
        async move { indexer.drain().await }
    });

    // Wait until gen 1's bulk request is in flight (batch already claimed!).
    arrived_rx.await.expect("bulk request arrived");

    // Record gen 2 as `building` before gen 1's completion commits.
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES (2, $1, $2, $3, 'building', now())",
    )
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed gen 2 mid-flight");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get 2")
        .expect("gen 2");
    let idx2 = base.at(&gen2);
    idx2.ensure().await.expect("create gen 2");

    release_tx.send(()).expect("release bulk request");
    drain_task.await.expect("join drain").expect("first drain");

    // Because gen 2 became writable before completion, the row was narrowed to
    // gen 2 instead of deleted.
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(Some(2), false)]
    );

    // Next drain picks up gen 2 as writable and delivers the document there.
    indexer.drain().await.expect("second drain");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![]
    );
    idx1.refresh().await.expect("refresh 1");
    idx2.refresh().await.expect("refresh 2");
    let svc1 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx1.clone(),
    );
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );
    assert_eq!(
        find(&svc1, community, "midflighttoken").await,
        vec![*msg.id.as_bytes()]
    );
    assert_eq!(
        find(&svc2, community, "midflighttoken").await,
        vec![*msg.id.as_bytes()]
    );

    idx1.delete().await.expect("delete gen 1");
    idx2.delete().await.expect("delete gen 2");
    proxy_task.abort();
}

async fn seed_active_and_building(
    db: &Db,
    base: &SearchIndex,
    building_created: bool,
) -> (SearchIndex, buzz_core::CommunityId, nostr::Event) {
    let community = search_suite::mk_community(db.pool(), "building-isolated.example").await;
    let keys = Keys::generate();
    let g2 = base.generation_names(2);
    let g3 = base.generation_names(3);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES \
             (2, $1, $2, $5, 'active', now() - interval '1 hour'), \
             (3, $3, $4, $5, 'building', CASE WHEN $6 THEN now() - interval '1 hour' END)",
    )
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(&g3.index_name)
    .bind(&g3.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .bind(building_created)
    .execute(db.pool())
    .await
    .expect("seed generations");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get")
        .expect("gen 2");
    let idx2 = base.at(&gen2);
    idx2.ensure().await.expect("create gen 2");
    sqlx::query(
        "INSERT INTO search_backfill (community_id, enqueued, completed_at, generation) \
         VALUES ($1, 0, now(), 2)",
    )
    .bind(community.as_uuid())
    .execute(db.pool())
    .await
    .expect("mark backfill complete");
    let msg = message(&keys, "activeisolatedword");
    db.insert_event(Scope::Home(community), &msg)
        .await
        .expect("insert");
    (idx2, community, msg)
}

/// A `building` generation whose index is gone must not stop live writes
/// from reaching the `active` generation, and the outbox row is narrowed to
/// the `building` generation (no `NULL` row remains).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn gone_building_index_does_not_stop_active_indexing() {
    let db = sync_db().await;
    let base = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: format!("test-{}-", Uuid::new_v4().simple()),
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let (idx2, community, msg) = seed_active_and_building(&db, &base, true).await;
    let indexer = Indexer::new(db.clone(), base.clone()).with_new_index_settle(Duration::ZERO);
    let task = tokio::spawn(indexer.run());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await
                == vec![(Some(3), false)]
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("active generation drained and narrowed outbox row to building gen 3");
    task.abort();
    idx2.refresh().await.expect("refresh");
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );
    assert_eq!(
        find(&svc2, community, "activeisolatedword").await,
        vec![*msg.id.as_bytes()],
        "active generation must keep receiving live writes"
    );
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(Some(3), false)],
        "outbox must hold one row tagged with the building generation and none with NULL"
    );
    idx2.delete().await.expect("delete gen 2");
}

/// A new `building` generation's settle wait must not pause live writes to
/// an `active` generation that settled long ago.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn building_settle_does_not_pause_active_indexing() {
    let db = sync_db().await;
    let base = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: format!("test-{}-", Uuid::new_v4().simple()),
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let (idx2, community, msg) = seed_active_and_building(&db, &base, false).await;
    let indexer =
        Indexer::new(db.clone(), base.clone()).with_new_index_settle(Duration::from_secs(20));
    let task = tokio::spawn(indexer.run());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await
                == vec![(Some(3), false)]
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("active generation must drain well before building's 20s settle finishes");
    task.abort();
    idx2.refresh().await.expect("refresh");
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );
    assert_eq!(
        find(&svc2, community, "activeisolatedword").await,
        vec![*msg.id.as_bytes()],
        "active generation must not wait out the building generation's settle time"
    );
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(Some(3), false)],
        "outbox must narrow to building gen 3 while it settles"
    );
    idx2.delete().await.expect("delete gen 2");
    if let Ok(Some(gen3)) = db.search_index_store().get(3).await {
        let _ = base.at(&gen3).delete().await;
    }
}

/// Repeated transient failures on a `building` generation must back off and
/// defer that generation independently so its retry rows at the queue head
/// never starve newer live rows destined for the healthy `active` generation.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn building_transient_failures_do_not_starve_active_indexing() {
    let db = sync_db().await;
    let upstream = opensearch_url();
    let faults = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (proxy_url, proxy_task) =
        start_alias_proxy(upstream, std::sync::Arc::clone(&faults), None).await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url: proxy_url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "starve.example").await;
    let keys = Keys::generate();

    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES \
             (1, $1, $2, $5, 'active', now()), \
             (2, $3, $4, $5, 'building', now())",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed generations");

    let gen1 = db
        .search_index_store()
        .get(1)
        .await
        .expect("get 1")
        .expect("gen 1");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get 2")
        .expect("gen 2");
    let idx1 = base.at(&gen1);
    let idx2 = base.at(&gen2);
    idx1.ensure().await.expect("create gen 1");
    idx2.ensure().await.expect("create gen 2");

    // Batch size of 2 so 5 queued rows span multiple batches and leave more
    // than a full batch of gen-2 retry rows at the queue head.
    let indexer = Indexer::new(db.clone(), base.clone()).with_batch_size(2);
    let svc1 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx1.clone(),
    );
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );

    faults.lock().await.insert(
        g2.write_alias.clone(),
        AliasFault::TransientItemFailure(g2.index_name.clone()),
    );

    let mut first_wave = Vec::new();
    for i in 0..5 {
        let m = message(&keys, &format!("starvewaveone{i}"));
        db.insert_event(Scope::Home(community), &m)
            .await
            .expect("insert first wave");
        first_wave.push(m);
    }

    let report = indexer
        .drain()
        .await
        .expect("first drain must complete active despite building failures");
    assert!(report.failed > 0);
    idx1.refresh().await.expect("refresh 1");
    idx2.refresh().await.expect("refresh 2");
    for (i, m) in first_wave.iter().enumerate() {
        assert_eq!(
            find(&svc1, community, &format!("starvewaveone{i}")).await,
            vec![*m.id.as_bytes()],
            "active must index every batch in the first wave, not stop after batch 1"
        );
        assert!(find(&svc2, community, &format!("starvewaveone{i}"))
            .await
            .is_empty());
        assert_eq!(
            outbox_rows_for_event(db.pool(), community, m.id.as_bytes()).await,
            vec![(Some(2), false)]
        );
    }

    // Queue head now holds 5 gen-2 retry rows (> 2 full batches) while gen 2
    // is still failing. Insert newer live rows and drain again: gen 2's probe
    // fails, defers gen 2, and the worker must still reach and index the new
    // live rows into active.
    let mut second_wave = Vec::new();
    for i in 0..2 {
        let m = message(&keys, &format!("starvewavetwo{i}"));
        db.insert_event(Scope::Home(community), &m)
            .await
            .expect("insert second wave");
        second_wave.push(m);
    }
    let report = indexer
        .drain()
        .await
        .expect("second drain must still index new live rows into active");
    assert!(report.failed > 0);
    idx1.refresh().await.expect("refresh 1");
    for (i, m) in second_wave.iter().enumerate() {
        assert_eq!(
            find(&svc1, community, &format!("starvewavetwo{i}")).await,
            vec![*m.id.as_bytes()],
            "gen-2 retry rows at queue head must not starve newer active rows"
        );
        assert_eq!(
            outbox_rows_for_event(db.pool(), community, m.id.as_bytes()).await,
            vec![(Some(2), false)]
        );
    }

    // Once building recovers, every queued row catches up and the outbox empties.
    faults.lock().await.clear();
    indexer.drain().await.expect("building catches up");
    idx2.refresh().await.expect("refresh 2");
    for (i, m) in first_wave.iter().enumerate() {
        assert_eq!(
            find(&svc2, community, &format!("starvewaveone{i}")).await,
            vec![*m.id.as_bytes()]
        );
        assert!(outbox_rows_for_event(db.pool(), community, m.id.as_bytes())
            .await
            .is_empty());
    }
    for (i, m) in second_wave.iter().enumerate() {
        assert_eq!(
            find(&svc2, community, &format!("starvewavetwo{i}")).await,
            vec![*m.id.as_bytes()]
        );
        assert!(outbox_rows_for_event(db.pool(), community, m.id.as_bytes())
            .await
            .is_empty());
    }

    idx1.delete().await.expect("delete gen 1");
    idx2.delete().await.expect("delete gen 2");
    proxy_task.abort();
}

/// When every target in a batch returns a whole-request error:
/// - active 400 + building 503 defers building and skips the community (`Ok`),
///   rather than failing the whole drain;
/// - active 503 + building 400 still returns `Err` so the worker backs off.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn mixed_whole_request_400_and_503_isolates_building_from_active() {
    let db = sync_db().await;
    let upstream = opensearch_url();
    let faults = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (proxy_url, proxy_task) =
        start_alias_proxy(upstream, std::sync::Arc::clone(&faults), None).await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url: proxy_url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "mixedwhole.example").await;
    let keys = Keys::generate();

    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES \
             (1, $1, $2, $5, 'active', now()), \
             (2, $3, $4, $5, 'building', now())",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed generations");

    let gen1 = db
        .search_index_store()
        .get(1)
        .await
        .expect("get 1")
        .expect("gen 1");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get 2")
        .expect("gen 2");
    let idx1 = base.at(&gen1);
    let idx2 = base.at(&gen2);
    idx1.ensure().await.expect("create gen 1");
    idx2.ensure().await.expect("create gen 2");

    let msg = message(&keys, "mixedwholerequestword");
    db.insert_event(Scope::Home(community), &msg)
        .await
        .expect("insert msg");

    let indexer = Indexer::new(db.clone(), base.clone());

    // Active 400 + building 503: building is deferred and active's rejection
    // only skips this community, so drain succeeds without a pass-wide error.
    {
        let mut f = faults.lock().await;
        f.insert(g1.write_alias.clone(), AliasFault::WholeRequestStatus(400));
        f.insert(g2.write_alias.clone(), AliasFault::WholeRequestStatus(503));
    }
    let report = indexer
        .drain()
        .await
        .expect("active 400 + building 503 must skip community, not fail drain");
    assert_eq!(report.failed, 1);
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(None, false)]
    );

    // Active 503 + building 400: active's non-rejected error must still fail
    // the drain so the worker backs off.
    {
        let mut f = faults.lock().await;
        f.clear();
        f.insert(g1.write_alias.clone(), AliasFault::WholeRequestStatus(503));
        f.insert(g2.write_alias.clone(), AliasFault::WholeRequestStatus(400));
    }
    assert!(
        indexer.drain().await.is_err(),
        "active 503 + building 400 must fail the drain"
    );
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(None, false)]
    );

    idx1.delete().await.expect("delete gen 1");
    idx2.delete().await.expect("delete gen 2");
    proxy_task.abort();
}

/// A `building` generation of a mapping version this build does not
/// support, as a newer release's `start` records, is skipped and never
/// created: live writes keep reaching `active`, and the outbox row is
/// narrowed to the `building` generation for a relay that supports it.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn an_unsupported_building_generation_does_not_stop_active_indexing() {
    let db = sync_db().await;
    let base = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: format!("test-{}-", Uuid::new_v4().simple()),
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let (idx2, community, msg) = seed_active_and_building(&db, &base, false).await;
    sqlx::query("UPDATE search_index_generations SET mapping_version = $1 WHERE generation = 3")
        .bind(i32::try_from(unsupported_version()).expect("version"))
        .execute(db.pool())
        .await
        .expect("record gen 3 at an unsupported version");
    let gen3 = db
        .search_index_store()
        .get(3)
        .await
        .expect("get")
        .expect("gen 3");
    let indexer = Indexer::new(db.clone(), base.clone()).with_new_index_settle(Duration::ZERO);
    let task = tokio::spawn(indexer.run());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await
                == vec![(Some(3), false)]
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("active generation drained and narrowed the outbox row to building gen 3");
    task.abort();
    idx2.refresh().await.expect("refresh");
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );
    assert_eq!(
        find(&svc2, community, "activeisolatedword").await,
        vec![*msg.id.as_bytes()],
        "active generation must keep receiving live writes"
    );
    assert!(
        !raw_exists(&gen3.index_name).await,
        "an index of an unsupported version is never created"
    );
    idx2.delete().await.expect("delete gen 2");
}
