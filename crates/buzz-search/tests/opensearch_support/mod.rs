//! Fixtures the OpenSearch sync test binaries share: database layers with
//! and without the search outbox, an index of the test's own, signed
//! messages and channels, search helpers, and an HTTP proxy in front of the
//! test cluster that injects faults.

// Each test binary uses its own subset of the helpers.
#![allow(dead_code)]

use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::channel::{ChannelType, ChannelVisibility};
use buzz_db::search_index::GenerationNames;
use buzz_db::search_outbox::SearchDocument;
use buzz_db::{search_outbox, Db, DbConfig, DeletionTarget, Scope};
use buzz_search::opensearch::{supports_mapping_version, SearchIndex, MAPPING_VERSION};
use buzz_search::{SearchQuery, SearchService, SearchSort};
use metrics_exporter_prometheus::PrometheusHandle;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use opensearch::http::transport::Transport;
use opensearch::indices::IndicesExistsParts;
use opensearch::OpenSearch;
use uuid::Uuid;

use crate::search_suite;
pub use crate::search_suite::{
    new_prefix, opensearch_client, opensearch_client_at, opensearch_url,
};

/// A database layer with the search outbox on, as the relay runs it when
/// OpenSearch is configured.
pub async fn sync_db() -> Db {
    let db = unsynced_db().await;
    db.enable_search_outbox().await.expect("enable outbox");
    db
}

/// A database layer as a relay without OpenSearch runs it: admission queues
/// nothing.
pub async fn unsynced_db() -> Db {
    let pool = search_suite::setup().await;
    pool.close().await;
    Db::new(&DbConfig {
        database_url: std::env::var("BUZZ_TEST_DATABASE_URL")
            .unwrap_or_else(|_| search_suite::TEST_DB_URL.into()),
        ..DbConfig::default()
    })
    .await
    .expect("connect database layer")
}

/// A new index of the test's own, recorded in `db` as the active generation
/// 1 and created (see [`search_suite::recorded_index`]), and its index-name
/// prefix.
pub async fn sync_index(db: &Db) -> (SearchIndex, String) {
    let prefix = new_prefix();
    let index = search_suite::recorded_index(db, &opensearch_client(&prefix)).await;
    (index, prefix)
}

/// Generation 1 at mapping `version`, named for it, recorded in `db` as
/// active and created with `mappings` and its write alias alone, as an index
/// of another shape would be. Returns `base` aimed at it.
pub async fn recorded_raw_index(
    db: &Db,
    base: &SearchIndex,
    version: i32,
    mappings: serde_json::Value,
) -> SearchIndex {
    let index_name = base.generation_names(1).index_name.replacen(
        &format!("messages-v{MAPPING_VERSION}-"),
        &format!("messages-v{version}-"),
        1,
    );
    let names = GenerationNames {
        write_alias: format!("{index_name}-write"),
        index_name,
    };
    let response = raw_client()
        .indices()
        .create(opensearch::indices::IndicesCreateParts::Index(
            &names.index_name,
        ))
        .body(serde_json::json!({
            "mappings": mappings,
            "aliases": { names.write_alias.clone(): {} }
        }))
        .send()
        .await
        .expect("create index");
    assert!(response.status_code().is_success());
    let store = db.search_index_store();
    let generation = store
        .register_first(names, version)
        .await
        .expect("record generation 1");
    store
        .mark_created(generation.generation)
        .await
        .expect("mark generation 1 created");
    base.at(&generation)
}

/// A search service over `db` that searches `index` as it is aimed, whatever
/// generation is recorded. Chain `with_index_registry` to follow the recorded
/// active generation instead.
pub fn service(db: &Db, index: &SearchIndex) -> SearchService {
    SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    )
}

/// A message signed `offset` seconds from now.
pub fn message_at(keys: &Keys, content: &str, offset: i64) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .custom_created_at(Timestamp::from(
            (Timestamp::now().as_secs() as i64 + offset) as u64,
        ))
        .sign_with_keys(keys)
        .expect("sign")
}

pub fn message(keys: &Keys, content: &str) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .sign_with_keys(keys)
        .expect("sign")
}

pub async fn find(service: &SearchService, community: CommunityId, q: &str) -> Vec<[u8; 32]> {
    search(service, community, q)
        .await
        .expect("search")
        .hits
        .into_iter()
        .map(|hit| hit.event_id)
        .collect()
}

pub async fn search(
    service: &SearchService,
    community: CommunityId,
    q: &str,
) -> Result<buzz_search::SearchResult, buzz_search::SearchError> {
    service
        .search(&SearchQuery {
            // A search of every kind stays on Postgres.
            kinds: Some(search_outbox::SEARCHABLE_KINDS.to_vec()),
            sort: SearchSort::Newest,
            ..search_suite::search_query(community, q)
        })
        .await
}

/// A mapping version this build does not support: a newer release's.
pub fn unsupported_version() -> u32 {
    let version = MAPPING_VERSION + 1;
    assert!(!supports_mapping_version(version as i32));
    version
}

pub fn raw_client() -> OpenSearch {
    OpenSearch::new(Transport::single_node(&opensearch_url()).expect("transport"))
}

pub fn signed_at(event: &Event) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("timestamp")
}

/// A channel of `community` created by `owner`.
pub async fn channel(db: &Db, community: CommunityId, owner: &Keys) -> Uuid {
    db.ensure_user(Scope::Home(community), owner.public_key().as_bytes())
        .await
        .expect("ensure user");
    db.create_channel(
        Scope::Home(community),
        &format!("sync-{}", Uuid::new_v4().simple()),
        ChannelType::Stream,
        ChannelVisibility::Open,
        None,
        owner.public_key().as_bytes(),
        None,
    )
    .await
    .expect("create channel")
    .id
}

/// A message in `channel`, signed `offset` seconds from now.
pub fn channel_message(
    keys: &Keys,
    channel: Uuid,
    kind: u16,
    content: &str,
    tags: &[&[&str]],
    offset: i64,
) -> Event {
    let mut all = vec![Tag::parse(["h", &channel.to_string()]).expect("h tag")];
    all.extend(
        tags.iter()
            .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
    );
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(all)
        .custom_created_at(Timestamp::from(
            (Timestamp::now().as_secs() as i64 + offset) as u64,
        ))
        .sign_with_keys(keys)
        .expect("sign")
}

/// Delete `target` with a NIP-09 deletion, as the relay stores one.
pub async fn delete(db: &Db, community: CommunityId, keys: &Keys, channel: Uuid, target: &Event) {
    let deletion = channel_message(keys, channel, 5, "", &[&["e", &target.id.to_hex()]], 2);
    let (_, _, deleted, _) = db
        .insert_deletion_event(
            Scope::Channel(community, channel),
            &deletion,
            None,
            &[DeletionTarget {
                event_id: target.id.as_bytes(),
                created_at: signed_at(target),
                parent_event_id: None,
                root_event_id: None,
            }],
            &Keys::generate(),
        )
        .await
        .expect("insert deletion");
    assert_eq!(deleted, vec![true]);
}

/// `index` aimed at the recorded active generation, or as it is while none
/// is recorded.
pub async fn active_index(db: &Db, index: &SearchIndex) -> SearchIndex {
    match buzz_db::search_index::active(db.pool())
        .await
        .expect("read generations")
    {
        Some(generation) => index.at(&generation),
        None => index.clone(),
    }
}

/// Wait until `count` messages of `community` match `q`, while the index
/// may still be missing.
pub async fn wait_until_found(
    db: &Db,
    index: &SearchIndex,
    service: &SearchService,
    community: CommunityId,
    q: &str,
    count: usize,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            // Fails until the indexer has created the index, and searches
            // fail while the service still reads a replaced one (for up to
            // its cache age).
            if active_index(db, index).await.refresh().await.is_ok()
                && search(service, community, q)
                    .await
                    .is_ok_and(|result| result.hits.len() == count)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("every stored message becomes searchable");
}

/// Wait until the active generation's index holds `count` of `community`'s
/// documents: a replaced index still answers searches for a while.
pub async fn wait_until_backfilled(
    db: &Db,
    index: &SearchIndex,
    community: CommunityId,
    count: u64,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let active = active_index(db, index).await;
            if active.refresh().await.is_ok()
                && active.count_community_documents(community).await.ok() == Some(count)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the active index is backfilled");
}

/// What the proxy does with the next bulk request.
pub enum Bulk {
    /// Forward it.
    Pass,
    /// Answer HTTP 429, as a throttling cluster does.
    Throttle,
    /// Answer HTTP 400 for the whole request, as OpenSearch does for an
    /// invalid bulk parameter or cluster-level rejection.
    Reject,
    /// Answer HTTP 413 whenever a bulk request body exceeds this byte limit,
    /// as OpenSearch's `http.max_content_length` or a gateway limit does.
    LimitBytes(usize),
    /// Forward every bulk request after this long, as a slow cluster does.
    Delay(Duration),
    /// Signal `arrived`, wait for `release`, then forward it.
    Hold {
        arrived: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
}

/// What the proxy does with the next index creation, signalling the
/// sender once it is done.
pub enum Create {
    /// Answer HTTP 503 without creating the index, as when the relay stops
    /// before its create reaches the cluster.
    Refuse(tokio::sync::oneshot::Sender<()>),
    /// Create the index, then answer HTTP 503, as when the relay stops
    /// right after the cluster created it.
    Lose(tokio::sync::oneshot::Sender<()>),
    /// Create the index on OpenSearch, signal `created`, wait for `release`,
    /// then return the real response.
    HoldAfter {
        created: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
}

/// An HTTP proxy in front of the test cluster that can throttle or hold
/// bulk requests, and refuse or lose an index creation. It keeps the last
/// search response, as the relay received it.
pub struct Proxy {
    url: String,
    bulk: std::sync::Arc<tokio::sync::Mutex<Bulk>>,
    create: std::sync::Arc<tokio::sync::Mutex<Option<Create>>>,
    searched: std::sync::Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Proxy {
    pub async fn start() -> Self {
        let bulk = std::sync::Arc::new(tokio::sync::Mutex::new(Bulk::Pass));
        let create = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let searched = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let state = (
            bulk.clone(),
            create.clone(),
            searched.clone(),
            reqwest::Client::new(),
            opensearch_url(),
        );
        let app = axum::Router::new()
            .fallback(proxy_request)
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let url = format!("http://{}", listener.local_addr().expect("proxy address"));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve proxy");
        });
        Self {
            url,
            bulk,
            create,
            searched,
            server,
        }
    }

    /// A client of the cluster behind this proxy, using `prefix`, for an
    /// indexer, which aims it at each recorded generation itself.
    pub fn index(&self, prefix: &str) -> SearchIndex {
        opensearch_client_at(&self.url, prefix)
    }

    /// The active generation recorded in `db`, reached through this proxy.
    pub async fn at(&self, db: &Db, prefix: &str) -> SearchIndex {
        active_index(db, &self.index(prefix)).await
    }

    pub async fn set(&self, bulk: Bulk) {
        *self.bulk.lock().await = bulk;
    }

    pub async fn set_create(&self, create: Create) {
        *self.create.lock().await = Some(create);
    }

    /// The body of the last `_search` response the cluster sent back.
    pub async fn last_search(&self) -> Option<serde_json::Value> {
        self.searched.lock().await.clone()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub type ProxyState = (
    std::sync::Arc<tokio::sync::Mutex<Bulk>>,
    std::sync::Arc<tokio::sync::Mutex<Option<Create>>>,
    std::sync::Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    reqwest::Client,
    String,
);

pub fn unavailable() -> axum::response::Response {
    axum::response::Response::builder()
        .status(503)
        .body(axum::body::Body::empty())
        .expect("unavailable response")
}

pub async fn proxy_request(
    axum::extract::State((bulk, create, searched, client, upstream)): axum::extract::State<
        ProxyState,
    >,
    request: axum::extract::Request,
) -> axum::response::Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("request body");
    // An index creation is a PUT of the index name alone.
    let creates =
        parts.method == axum::http::Method::PUT && parts.uri.path().matches('/').count() == 1;
    let mut lost = None;
    let mut hold_after = None;
    if creates {
        match create.lock().await.take() {
            None => {}
            Some(Create::Refuse(done)) => {
                let _ = done.send(());
                return unavailable();
            }
            Some(Create::Lose(done)) => lost = Some(done),
            Some(Create::HoldAfter { created, release }) => hold_after = Some((created, release)),
        }
    }
    if parts.uri.path().ends_with("/_bulk") {
        let action = std::mem::replace(&mut *bulk.lock().await, Bulk::Pass);
        match action {
            Bulk::Pass => {}
            Bulk::Throttle => {
                *bulk.lock().await = Bulk::Throttle;
                return axum::response::Response::builder()
                    .status(429)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"error":{"type":"too_many_requests"},"status":429}"#,
                    ))
                    .expect("throttled response");
            }
            Bulk::Reject => {
                *bulk.lock().await = Bulk::Reject;
                return axum::response::Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"error":{"type":"illegal_argument_exception"},"status":400}"#,
                    ))
                    .expect("rejected response");
            }
            Bulk::LimitBytes(limit) => {
                *bulk.lock().await = Bulk::LimitBytes(limit);
                if body.len() > limit {
                    return axum::response::Response::builder()
                        .status(413)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            r#"{"error":{"type":"content_too_large"},"status":413}"#,
                        ))
                        .expect("413 response");
                }
            }
            Bulk::Delay(delay) => {
                *bulk.lock().await = Bulk::Delay(delay);
                tokio::time::sleep(delay).await;
            }
            Bulk::Hold { arrived, release } => {
                let _ = arrived.send(());
                let _ = release.await;
            }
        }
    }
    let searches = parts.uri.path().ends_with("/_search");
    let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    let mut forward = client
        .request(parts.method, format!("{upstream}{path}"))
        .body(body);
    if let Some(content_type) = parts.headers.get("content-type") {
        forward = forward.header("content-type", content_type);
    }
    let response = forward.send().await.expect("forward to OpenSearch");
    if let Some(done) = lost {
        assert!(response.status().is_success(), "the index is created");
        let _ = done.send(());
        return unavailable();
    }
    if let Some((created, release)) = hold_after {
        assert!(response.status().is_success(), "the index is created");
        let _ = created.send(());
        let _ = release.await;
    }
    let mut builder = axum::response::Response::builder().status(response.status().as_u16());
    if let Some(content_type) = response.headers().get("content-type") {
        builder = builder.header("content-type", content_type);
    }
    let bytes = response.bytes().await.expect("OpenSearch response");
    if searches {
        *searched.lock().await = serde_json::from_slice(&bytes).ok();
    }
    builder
        .body(axum::body::Body::from(bytes))
        .expect("proxied response")
}

/// A stored message's document in a listed open stream channel (see
/// [`channel`]) with `content` as its text.
pub fn document_of(event: &Event, channel: Uuid, content: &str) -> SearchDocument {
    SearchDocument {
        event_id: event.id.to_bytes(),
        kind: 9,
        pubkey: event.pubkey.to_bytes(),
        channel_id: Some(channel),
        created_at: signed_at(event),
        content: content.into(),
        channel_type: Some("stream".into()),
        author_owner: None,
        thread_root: None,
        mentions: Vec::new(),
        has: Vec::new(),
        open: true,
    }
}

/// The next value of the version sequence batches read.
pub async fn next_version(db: &Db) -> i64 {
    sqlx::query_scalar("SELECT nextval('search_index_version')")
        .fetch_one(db.pool())
        .await
        .expect("next version")
}

/// Record generations straight into the registry at [`MAPPING_VERSION`], in
/// one transaction so they share one `now()`. Each row is `(generation,
/// names, state, created)`, where `created` is how long ago its index was
/// created, or `None` while it is not. A `retired` row is retired now.
pub async fn seed_generations(db: &Db, rows: &[(i64, &GenerationNames, &str, Option<Duration>)]) {
    let mut tx = db.pool().begin().await.expect("begin");
    for (generation, names, state, created) in rows {
        sqlx::query(
            "INSERT INTO search_index_generations \
                 (generation, index_name, write_alias, mapping_version, state, \
                  index_created_at, retired_at) \
             VALUES ($1, $2, $3, $4, $5::text, now() - $6 * interval '1 second', \
                     CASE WHEN $5::text = 'retired' THEN now() END)",
        )
        .bind(generation)
        .bind(&names.index_name)
        .bind(&names.write_alias)
        .bind(MAPPING_VERSION as i32)
        .bind(state)
        .bind(created.map(|age| age.as_secs_f64()))
        .execute(&mut *tx)
        .await
        .expect("seed generation");
    }
    tx.commit().await.expect("commit generations");
}

/// `base` aimed at recorded generation `generation`.
pub async fn recorded(db: &Db, base: &SearchIndex, generation: i64) -> SearchIndex {
    let recorded = db
        .search_index_store()
        .get(generation)
        .await
        .expect("read generation")
        .expect("generation is recorded");
    base.at(&recorded)
}

/// Each generation's number and state, oldest first.
pub async fn generation_states(db: &Db) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT generation, state FROM search_index_generations ORDER BY generation")
        .fetch_all(db.pool())
        .await
        .expect("generations")
}

/// Whether the cluster holds an index or alias named `name`.
pub async fn raw_exists(name: &str) -> bool {
    let response = raw_client()
        .indices()
        .exists(IndicesExistsParts::Index(&[name]))
        .send()
        .await
        .expect("exists");
    match response.status_code().as_u16() {
        200 => true,
        404 => false,
        status => panic!("exists answered HTTP {status}"),
    }
}

/// The text of series `series` in `scrape` (a name, with its labels if it
/// has any), if it is recorded.
pub fn series_text(scrape: &PrometheusHandle, series: &str) -> Option<String> {
    scrape.render().lines().find_map(|line| {
        line.strip_prefix(series)?
            .strip_prefix(' ')
            .map(str::to_owned)
    })
}

/// A series' value in `scrape`, unrounded, zero while it is unrecorded.
pub fn series_value(scrape: &PrometheusHandle, series: &str) -> f64 {
    series_text(scrape, series).map_or(0.0, |value| value.parse().expect("metric value"))
}

/// A series' value in `scrape`, zero while it is unrecorded.
pub fn series(scrape: &PrometheusHandle, series: &str) -> u64 {
    series_value(scrape, series) as u64
}

/// The search backend fixed at one setting, shadowing every search.
pub fn fixed_backend(setting: buzz_search::BackendSetting) -> buzz_search::BackendGetter {
    std::sync::Arc::new(move || (setting, 100))
}
