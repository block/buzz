use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request as HttpRequest,
};
use base64::Engine;
use buzz_core::{
    channel::{ChannelType, ChannelVisibility},
    CommunityId,
};
use buzz_db::Scope;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::Arc};
use tower::ServiceExt;
use uuid::Uuid;

struct Fixture {
    state: Arc<AppState>,
    host: String,
    community: CommunityId,
    channel: Uuid,
    keys: Keys,
    root: Event,
    pool: sqlx::PgPool,
}

impl Fixture {
    async fn new() -> Self {
        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap();
        let mut state = (*state).clone();
        // Use production after_connect policy (isolation and
        // session timeouts), not raw SQLx pools that mask deployed failures.
        state.db = production_db(buzz_db::DbConfig::default()).await;
        Arc::make_mut(&mut state.config).require_auth_token = true;
        state.nip98_replay = Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(
            state.redis_pool.clone(),
        ));
        let state = Arc::new(state);
        let host = format!("tw-{}.local", Uuid::new_v4());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap()
            .id;
        let channel = Uuid::new_v4();
        let keys = Keys::generate();
        private_channel(&state.db, community, channel, &keys).await;
        let root = event(&keys, channel, 9, "root", None, Timestamp::now().as_secs());
        state
            .db
            .insert_event(Scope::Channel(community, channel), &root)
            .await
            .unwrap();
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        Self {
            state,
            host,
            community,
            channel,
            keys,
            root,
            pool,
        }
    }
    fn filter(&self) -> Value {
        json!({"thread_window":true,"#h":[self.channel],"#e":[self.root.id.to_hex()],
            "kinds":[9],"limit":50,"include_aux":true})
    }
    async fn post(&self, key: &Keys, path: &str, body: Value) -> (StatusCode, Value) {
        post(self.state.clone(), &self.host, key, path, body).await
    }
    async fn query(&self, filter: &Value) -> Value {
        let (status, body) = self.post(&self.keys, "/query", json!([filter])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
    async fn tombstone(&self, event: &Event) {
        sqlx::query("UPDATE events SET deleted_at=now() WHERE community_id=$1 AND id=$2")
            .bind(self.community.as_uuid())
            .bind(event.id.to_bytes().to_vec())
            .execute(&self.pool)
            .await
            .unwrap();
    }
    // Bulk budget fixtures need structurally readable rows, not valid signatures.
    async fn copy_aux(&self, source: &Event, count: i32, content: &str) {
        sqlx::query("INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,received_at,channel_id) \
            SELECT community_id,decode(md5(n::text)||md5(('aux'||n)::text),'hex'),pubkey,created_at,kind,tags,$4,sig,received_at,channel_id \
            FROM events CROSS JOIN generate_series(1,$3) n WHERE community_id=$1 AND id=$2")
            .bind(self.community.as_uuid()).bind(source.id.to_bytes().to_vec())
            .bind(count).bind(content).execute(&self.pool).await.unwrap();
    }
    async fn reply(&self, n: usize) -> Event {
        self.reply_to(
            &self.root,
            &format!("reply {n}"),
            self.root.created_at.as_secs() + n as u64,
        )
        .await
    }
    async fn reply_to(&self, root: &Event, content: &str, at: u64) -> Event {
        let reply = event(&self.keys, self.channel, 9, content, Some(root), at);
        let ts = chrono::DateTime::from_timestamp(reply.created_at.as_secs() as i64, 0).unwrap();
        let root_ts =
            chrono::DateTime::from_timestamp(root.created_at.as_secs() as i64, 0).unwrap();
        self.state
            .db
            .insert_event_with_thread_metadata(
                Scope::Channel(self.community, self.channel),
                &reply,
                Some(buzz_db::event::ThreadMetadataParams {
                    event_id: &reply.id.to_bytes(),
                    event_created_at: ts,
                    channel_id: self.channel,
                    parent_event_id: Some(&root.id.to_bytes()),
                    parent_event_created_at: Some(root_ts),
                    root_event_id: Some(&root.id.to_bytes()),
                    root_event_created_at: Some(root_ts),
                    depth: 1,
                    broadcast: false,
                }),
            )
            .await
            .unwrap();
        reply
    }
    /// Store `event` as historical data that reached the store another way
    /// would be: ingest's clock check and the store's channel-event floor
    /// refuse backdated events.
    async fn insert_raw(&self, event: &Event) {
        sqlx::query(
            "INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,received_at,channel_id) \
             VALUES ($1,$2,$3,to_timestamp($4),$5,$6,$7,$8,now(),$9)",
        )
        .bind(self.community.as_uuid())
        .bind(event.id.to_bytes().to_vec())
        .bind(event.pubkey.to_bytes().to_vec())
        .bind(event.created_at.as_secs() as f64)
        .bind(event.kind.as_u16() as i32)
        .bind(serde_json::to_value(&event.tags).unwrap())
        .bind(&event.content)
        .bind(event.sig.serialize().to_vec())
        .bind(self.channel)
        .execute(&self.pool)
        .await
        .unwrap();
    }
    async fn aux(&self, kind: u16, target: &Event, channel: Option<Uuid>) -> Event {
        let aux = event(
            &self.keys,
            channel.unwrap_or(self.channel),
            kind,
            &format!("aux {}", Uuid::new_v4()),
            Some(target),
            self.root.created_at.as_secs() + 60,
        );
        self.state
            .db
            .insert_event(Scope::channel_or_home(self.community, channel), &aux)
            .await
            .unwrap();
        aux
    }
    fn bounds(&self, response: &Value, filter: &Value) -> Value {
        self.bounds_on_host(response, filter, &self.host)
    }
    fn bounds_on_host(&self, response: &Value, filter: &Value, host: &str) -> Value {
        let request = Request::parse(filter).unwrap();
        let bounds = response
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["kind"] == 39007)
            .collect::<Vec<_>>();
        assert_eq!(bounds.len(), 1, "{response}");
        let event: Event = serde_json::from_value(bounds[0].clone()).unwrap();
        event.verify().unwrap();
        assert_eq!(event.pubkey, self.state.relay_keypair.public_key());
        let tags: Value = serde_json::to_value(&event.tags).unwrap();
        assert_eq!(
            tags,
            json!([
                ["d", request.binding(host, &self.keys.public_key().to_hex())],
                ["h", request.channel.to_string()],
                ["e", request.root]
            ])
        );
        let content: Value = serde_json::from_str(&event.content).unwrap();
        assert_eq!(content["version"], 1);
        assert_eq!(content["direction"], "older");
        assert_eq!(
            content["has_more"].as_bool().unwrap(),
            !content["next_cursor"].is_null()
        );
        content
    }
}

async fn production_db(config: buzz_db::DbConfig) -> buzz_db::Db {
    production_db_at(crate::test_support::database_url(), config).await
}

/// [`production_db`] at another URL, such as a proxy in front of the test database.
async fn production_db_at(database_url: String, mut config: buzz_db::DbConfig) -> buzz_db::Db {
    config.database_url = database_url;
    config.max_connections = 5;
    buzz_db::Db::new(&config).await.unwrap()
}

async fn private_channel(db: &buzz_db::Db, community: CommunityId, channel: Uuid, owner: &Keys) {
    db.create_channel_with_id(
        Scope::Channel(community, channel),
        "thread-window",
        ChannelType::Stream,
        ChannelVisibility::Private,
        None,
        &owner.public_key().to_bytes(),
        None,
    )
    .await
    .unwrap();
}

fn ids(response: &Value, kind: Option<u16>) -> Vec<&str> {
    response
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| kind.is_none_or(|kind| e["kind"] == kind))
        .map(|e| e["id"].as_str().unwrap())
        .collect()
}

fn event(
    keys: &Keys,
    channel: Uuid,
    kind: u16,
    content: &str,
    target: Option<&Event>,
    ts: u64,
) -> Event {
    let mut tags = vec![Tag::parse(["h", &channel.to_string()]).unwrap()];
    if let Some(target) = target {
        tags.push(Tag::parse(["e", &target.id.to_hex(), "", "reply"]).unwrap());
    }
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(ts))
        .sign_with_keys(keys)
        .unwrap()
}

async fn post(
    state: Arc<AppState>,
    host: &str,
    keys: &Keys,
    path: &str,
    value: Value,
) -> (StatusCode, Value) {
    let body = serde_json::to_vec(&value).unwrap();
    let proof = EventBuilder::new(Kind::Custom(27235), "")
        .tags([
            Tag::parse(["u", &format!("https://{host}{path}")]).unwrap(),
            Tag::parse(["method", "POST"]).unwrap(),
            Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).unwrap(),
            Tag::parse(["nonce", &Uuid::new_v4().to_string()]).unwrap(),
        ])
        .sign_with_keys(keys)
        .unwrap();
    let auth = format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&proof).unwrap())
    );
    let response = crate::router::build_router(state)
        .oneshot(
            HttpRequest::builder()
                .method("POST")
                .uri(path)
                .header("host", host)
                .header("authorization", auth)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn repository_reactions() -> (Fixture, Uuid, Keys, Event, Event) {
    let f = Fixture::new().await;
    let repo_channel = Uuid::new_v4();
    private_channel(&f.state.db, f.community, repo_channel, &f.keys).await;
    let owner = f.keys.public_key().to_hex();
    let outsider = Keys::generate();
    sqlx::query(
        "INSERT INTO git_repo_names (community_id, repo_id, owner_pubkey, channel_id)
         VALUES ($1, 'example', $2, $3)",
    )
    .bind(f.community.as_uuid())
    .bind(&owner)
    .bind(repo_channel)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role)
         VALUES ($1, $2, $3, 'member')",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .bind(outsider.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .unwrap();
    let issue = EventBuilder::new(Kind::Custom(1621), "repository issue")
        .tag(Tag::parse(["a", &format!("30617:{owner}:example")]).unwrap())
        .sign_with_keys(&f.keys)
        .unwrap();
    f.state
        .db
        .insert_event(Scope::Home(f.community), &issue)
        .await
        .unwrap();
    let ordinary = f.aux(7, &f.root, Some(f.channel)).await;
    let reaction = EventBuilder::new(Kind::Custom(7), "repository reaction")
        .tags([
            Tag::parse(["e", &issue.id.to_hex()]).unwrap(),
            Tag::parse(["e", &f.root.id.to_hex()]).unwrap(),
        ])
        .sign_with_keys(&f.keys)
        .unwrap();
    f.state
        .db
        .insert_event(Scope::Channel(f.community, f.channel), &reaction)
        .await
        .unwrap();
    (f, repo_channel, outsider, ordinary, reaction)
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn main_window_rechecks_stale_replica_membership() {
    let (mut f, repo_channel, _, ordinary, reaction) = repository_reactions().await;
    let filter = json!({"top_level":true,"#h":[f.channel],"kinds":[7]});
    assert!(ids(&f.query(&filter).await, Some(7)).contains(&reaction.id.to_hex().as_str()));

    // Freeze membership on one reader connection before revoking it on the writer.
    let replica = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&crate::test_support::database_url())
        .await
        .unwrap();
    sqlx::query("CREATE TEMP TABLE channel_members AS SELECT * FROM public.channel_members WHERE community_id=$1")
        .bind(f.community.as_uuid()).execute(&replica).await.unwrap();
    sqlx::query("UPDATE channel_members SET removed_at=now() WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3")
        .bind(f.community.as_uuid()).bind(repo_channel).bind(f.keys.public_key().to_bytes().as_slice())
        .execute(&f.pool).await.unwrap();
    let mut db = buzz_db::Db::from_pools(f.pool.clone(), replica);
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(60)));
    db.fence().force_open_for_tests(chrono::Utc::now());
    Arc::make_mut(&mut f.state).db = db;
    for include_aux in [false, true] {
        let filter =
            json!({"top_level":true,"#h":[f.channel],"kinds":[7],"include_aux":include_aux});
        let routes = &crate::api::bridge::WINDOW_ROUTES;
        let (response, observed) = routes
            .scope(Default::default(), async {
                let response = f.query(&filter).await;
                (response, routes.with(|r| r.take()))
            })
            .await;
        let rows = ids(&response, Some(7));
        assert_eq!(observed, [false]);
        assert_eq!(rows, [ordinary.id.to_hex()]);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn auxiliary_windows_apply_current_repository_audience() {
    let (f, repo_channel, outsider, ordinary, reaction) = repository_reactions().await;
    let deletion = f.aux(5, &reaction, None).await;
    let filters = [
        f.filter(),
        json!({"top_level":true,"#h":[f.channel],"kinds":[9],"include_aux":true}),
        json!({"depth_limit":1,"#h":[f.channel],"#e":[f.root.id.to_hex()],"kinds":[9],
            "include_aux":true}),
    ];

    let mut pages = Vec::new();
    for include_aux in [false, true] {
        let filter =
            json!({"top_level":true,"#h":[f.channel],"kinds":[7],"include_aux":include_aux});
        assert_eq!(ids(&f.query(&filter).await, Some(7)).len(), 2);
        let (status, response) = f.post(&outsider, "/query", json!([filter])).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        pages.push(
            ids(&response, Some(7))
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        );
    }

    assert_eq!(pages, vec![vec![ordinary.id.to_hex()]; 2]);
    for filter in &filters {
        let response = f.query(filter).await;
        assert_eq!(ids(&response, Some(7)).len(), 2, "{filter}");
        // Only NIP-CW follows the second hop from the reaction to its deletion.
        if filter["thread_window"] == true {
            assert_eq!(ids(&response, Some(5)), [deletion.id.to_hex()], "{filter}");
        } else {
            assert!(ids(&response, Some(5)).is_empty(), "{filter}");
        }
        let (status, response) = f.post(&outsider, "/query", json!([filter])).await;
        assert_eq!(status, StatusCode::OK, "{filter}: {response}");
        assert_eq!(ids(&response, Some(7)), [ordinary.id.to_hex()], "{filter}");
        assert!(ids(&response, Some(5)).is_empty(), "{filter}");
    }

    sqlx::query(
        "UPDATE channel_members SET removed_at = now()
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(repo_channel)
    .bind(f.keys.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .unwrap();
    for filter in &filters {
        let response = f.query(filter).await;
        assert_eq!(ids(&response, Some(7)), [ordinary.id.to_hex()], "{filter}");
        assert!(ids(&response, Some(5)).is_empty(), "{filter}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_window_real_query_signed_bounds_and_sentinel_aux() {
    let f = Fixture::new().await;
    let filter = f.filter();
    let empty = f.query(&filter).await;
    assert_eq!(f.bounds(&empty, &filter)["has_more"], false);
    let mut replies = Vec::new();
    for n in 0..51 {
        replies.push(f.reply(n).await);
    }
    let sentinel_aux = f.aux(7, &replies[0], Some(f.channel)).await;
    let reaction = f.aux(7, &replies[50], Some(f.channel)).await;
    let deletion = f.aux(5, &reaction, None).await;
    f.tombstone(&reaction).await;
    let root_edit = f.aux(40003, &f.root, Some(f.channel)).await;
    let page = f.query(&filter).await;
    let rows = ids(&page, Some(9));
    assert_eq!(rows.len(), 50);
    assert_eq!(rows[0], replies[50].id.to_hex());
    assert_eq!(rows[49], replies[1].id.to_hex());
    let all = ids(&page, None);
    for (event, present) in [
        (&sentinel_aux, false),
        (&reaction, false),
        (&deletion, true),
        (&root_edit, true),
    ] {
        assert_eq!(all.contains(&event.id.to_hex().as_str()), present);
    }
    let bounds = f.bounds(&page, &filter);
    assert_eq!(bounds["has_more"], true);
    assert_eq!(bounds["next_cursor"]["id"], replies[1].id.to_hex());
    let mut next = filter.clone();
    next["until"] = bounds["next_cursor"]["created_at"].clone();
    next["before_id"] = bounds["next_cursor"]["id"].clone();
    let tail = f.query(&next).await;
    assert_eq!(f.bounds(&tail, &next)["next_cursor"], Value::Null);
    assert_eq!(ids(&tail, Some(9)), [replies[0].id.to_hex()]);
    // Actual mobile sentinel + unbounded depth remain valid ONLY in legacy.
    // Both cursor spellings and absent/false opt-in preserve ASC/ASC and no bounds.
    for flag in [None, Some(false)] {
        for (ts_key, id_key) in [
            ("thread_cursor", "thread_cursor_id"),
            ("threadCursor", "threadCursorId"),
        ] {
            let mut legacy = json!({"#h":[f.channel],"#e":[f.root.id.to_hex()],"kinds":[9],
                "depth_limit":2147483647,"limit":2});
            legacy[ts_key] = json!(-1);
            if let Some(flag) = flag {
                legacy["thread_window"] = json!(flag);
            }
            let old = f.query(&legacy).await;
            assert_eq!(old[0]["id"], replies[0].id.to_hex());
            assert_eq!(old[1]["id"], replies[1].id.to_hex());
            assert_eq!(old.as_array().unwrap().len(), 2);
            legacy[ts_key] = json!(replies[1].created_at.as_secs());
            legacy[id_key] = json!(replies[1].id.to_hex());
            let next = f.query(&legacy).await;
            assert_eq!(next[0]["id"], replies[2].id.to_hex());
            assert_eq!(next[1]["id"], replies[3].id.to_hex());
            assert_eq!(next.as_array().unwrap().len(), 2);
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_window_real_query_denial_revocation_and_colliding_tenants() {
    let f = Fixture::new().await;
    f.reply(0).await;
    let filter = f.filter();
    let outsider = Keys::generate();
    let (status, denied) = f.post(&outsider, "/query", json!([filter])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(denied, json!([]));
    let other_host = format!("other-{}.local", Uuid::new_v4());
    let other = f
        .state
        .db
        .ensure_configured_community(Scope::Fleet, &other_host)
        .await
        .unwrap()
        .id;
    private_channel(&f.state.db, other, f.channel, &f.keys).await;
    // Same channel ID, same accessible reader, absent root in the other tenant.
    let (status, other_page) = post(
        f.state.clone(),
        &other_host,
        &f.keys,
        "/query",
        json!([filter]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        other_page,
        json!([]),
        "absent root must not sign exhaustion"
    );
    f.query(&filter).await;
    // Prime the usual cached access, then revoke directly on the writer without
    // cache invalidation (the shape of cross-node delayed invalidation).
    assert!(f
        .state
        .get_accessible_channel_ids_cached(f.community, &f.keys.public_key().to_bytes())
        .await
        .unwrap()
        .contains(&f.channel));
    sqlx::query(
        "UPDATE channel_members SET removed_at=now() WHERE community_id=$1 AND channel_id=$2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&f.pool)
    .await
    .unwrap();
    assert!(
        f.state
            .get_accessible_channel_ids_cached(f.community, &f.keys.public_key().to_bytes())
            .await
            .unwrap()
            .contains(&f.channel),
        "control: cached access must still be stale"
    );
    let (status, revoked) = f.post(&f.keys, "/query", json!([filter])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(revoked, json!([]));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_window_real_query_validation_forgery_and_sql_failure() {
    let f = Fixture::new().await;
    for (key, val) in [
        ("until", json!(1)),
        ("before_id", json!("z".repeat(64))),
        ("top_level", json!(true)),
        ("thread_cursor", json!(1)),
        ("depth_limit", json!(0)),
        ("authors", json!([f.keys.public_key().to_hex()])),
        ("page", json!(1)),
    ] {
        let mut filter = f.filter();
        filter[key] = val;
        let (status, body) = f.post(&f.keys, "/query", json!([filter])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let forged = event(
        &f.keys,
        f.channel,
        39007,
        "{}",
        None,
        Timestamp::now().as_secs(),
    );
    let (status, body) = f
        .post(&f.keys, "/events", serde_json::to_value(forged).unwrap())
        .await;
    assert!(
        !status.is_success() || body["accepted"] == false,
        "{status}: {body}"
    );
    assert!(body.to_string().contains("relay-only"), "{body}");
    // A required SQL read blocked by DDL must error, not sign empty bounds.
    let mut lock = f.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE thread_metadata IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let (status, body) = f.post(&f.keys, "/query", json!([f.filter()])).await;
    assert!(status.is_server_error(), "{status}: {body}");
    lock.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_window_scope_roots_and_aggregate_budgets() {
    let f = Fixture::new().await;
    let filter = f.filter();
    let (status, body) = f
        .post(&f.keys, "/query", json!(vec![filter.clone(); 5]))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    for other in [
        json!({"kinds":[20001]}),
        json!({"kinds":[9],"search":"x"}),
        json!({"kinds":[9],"thread_cursor":-1,"depth_limit":2147483647}),
    ] {
        let (status, body) = f.post(&f.keys, "/query", json!([filter, other])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    // Neither a private non-conversation root nor a root in another channel
    // may authorize aux, even when the aux itself is in the requested channel.
    let other_channel = Uuid::new_v4();
    private_channel(&f.state.db, f.community, other_channel, &Keys::generate()).await;
    for (channel, kind) in [(f.channel, 30300), (other_channel, 9)] {
        let root = event(
            &f.keys,
            channel,
            kind,
            "hidden root",
            None,
            f.root.created_at.as_secs(),
        );
        f.state
            .db
            .insert_event(Scope::Channel(f.community, channel), &root)
            .await
            .unwrap();
        f.aux(40003, &root, Some(f.channel)).await;
        let mut hidden_filter = filter.clone();
        hidden_filter["#e"] = json!([root.id.to_hex()]);
        let body = f.query(&hidden_filter).await;
        assert_eq!(
            body,
            json!([]),
            "hidden roots return neither aux nor bounds"
        );
    }

    // Real bounded payloads: one 4.8 MiB page passes, two in the same request
    // exceed 8 MiB. A per-window (instead of per-query) ledger fails this test.
    let aux = f.aux(40003, &f.root, Some(f.channel)).await;
    f.copy_aux(&aux, 80, &"x".repeat(60_000)).await;
    f.query(&filter).await;
    let (status, two) = f.post(&f.keys, "/query", json!([filter, filter])).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{two}");
    assert!(two.to_string().contains("byte budget"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_window_router_aux_row_cap_and_corrupt_page() {
    let f = Fixture::new().await;
    let aux = f.aux(40003, &f.root, Some(f.channel)).await;
    for n in 0..51 {
        f.reply(n).await;
    }
    f.copy_aux(&aux, 8200, "fixture").await;
    let (status, body) = f.post(&f.keys, "/query", json!([f.filter()])).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body["error"].as_str().unwrap().contains("raw row budget"));
    // Keep 1,001 rows and corrupt one guaranteed to lie on the first raw page.
    sqlx::query("DELETE FROM events WHERE community_id=$1 AND kind=40003 AND id NOT IN \
        (SELECT id FROM events WHERE community_id=$1 AND kind=40003 ORDER BY created_at DESC,id ASC LIMIT 1001)")
        .bind(f.community.as_uuid()).execute(&f.pool).await.unwrap();
    // Positive control: the same 1,001 raw rows succeed before corruption.
    let complete = f.query(&f.filter()).await;
    assert_eq!(complete.as_array().unwrap().len(), 1052);
    assert_eq!(f.bounds(&complete, &f.filter())["has_more"], true);
    sqlx::query("UPDATE events SET sig='\\x00' WHERE community_id=$1 AND id = \
        (SELECT id FROM events WHERE community_id=$1 AND kind=40003 ORDER BY created_at DESC,id ASC OFFSET 500 LIMIT 1)")
        .bind(f.community.as_uuid()).execute(&f.pool).await.unwrap();
    let (status, body) = f.post(&f.keys, "/query", json!([f.filter()])).await;
    assert!(status.is_server_error(), "{status}: {body}");
    assert_eq!(body, json!({"error":"internal server error"}));
}

mod failure_postgres_tests;

mod review_postgres_tests;

/// A deletion of an author-only event is private by its `k` tag alone. Neither
/// window's aux closure returns one to anyone but its signer, and a read by id
/// stays author-only after its target is physically gone. The window fixtures
/// exercise stored deletions with privacy tags that disagree with their targets.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn private_deletions_reach_only_their_signer_through_windows_and_id_reads() {
    let f = Fixture::new().await;
    let reply = f.reply(0).await;
    let reply_reaction = f.aux(7, &reply, Some(f.channel)).await;
    let signer = Keys::generate();
    let deletion = |target: &str, k: &str| {
        EventBuilder::new(Kind::EventDeletion, "")
            .tags([
                Tag::parse(["e", target]).unwrap(),
                Tag::parse(["k", k]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(f.root.created_at.as_secs() + 120))
            .sign_with_keys(&signer)
            .unwrap()
    };
    let reminder = buzz_core::kind::KIND_EVENT_REMINDER.to_string();
    let thread_private = deletion(&reply_reaction.id.to_hex(), &reminder);
    let thread_public = deletion(&reply_reaction.id.to_hex(), "7");
    let channel_private = deletion(&f.root.id.to_hex(), &reminder);
    let channel_public = deletion(&f.root.id.to_hex(), "9");
    let reminder_target = EventBuilder::new(
        Kind::Custom(buzz_core::kind::KIND_EVENT_REMINDER as u16),
        "",
    )
    .tag(Tag::parse(["d", "fixture-reminder"]).unwrap())
    .custom_created_at(Timestamp::from(f.root.created_at.as_secs() + 119))
    .sign_with_keys(&signer)
    .unwrap();
    f.state
        .db
        .insert_event(Scope::Home(f.community), &reminder_target)
        .await
        .unwrap();
    let retained_deletion = deletion(&reminder_target.id.to_hex(), &reminder);
    let orphan_private = deletion(&"ab".repeat(32), &reminder);
    for event in [
        &thread_private,
        &thread_public,
        &channel_private,
        &channel_public,
        &retained_deletion,
        &orphan_private,
    ] {
        f.state
            .db
            .insert_event(Scope::Home(f.community), event)
            .await
            .unwrap();
    }

    let thread = f.query(&f.filter()).await;
    let thread = ids(&thread, Some(5));
    assert!(thread.contains(&thread_public.id.to_hex().as_str()));
    assert!(!thread.contains(&thread_private.id.to_hex().as_str()));

    let window = json!({"top_level":true,"#h":[f.channel],"kinds":[9],"include_aux":true});
    let window = f.query(&window).await;
    let window = ids(&window, Some(5));
    assert!(window.contains(&channel_public.id.to_hex().as_str()));
    assert!(!window.contains(&channel_private.id.to_hex().as_str()));

    let stamp: Option<String> = sqlx::query_scalar(
        "SELECT repo_coordinate FROM events WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(retained_deletion.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(stamp.as_deref(), Some(""));
    let removed = sqlx::query("DELETE FROM events WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(reminder_target.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(removed.rows_affected(), 1);

    let retained_id = retained_deletion.id.to_hex();
    let by_id = json!([{"ids":[retained_id, orphan_private.id.to_hex()]}]);
    for (reader, expected) in [(&f.keys, vec![]), (&signer, vec![retained_id.as_str()])] {
        let (status, body) = f.post(reader, "/query", by_id.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(ids(&body, Some(5)), expected, "{body}");
    }
}

/// A deletion stored before deletions applied atomically can sit beside a
/// target that is still live. No resend can repair the row once it is older
/// than the ingest timestamp window. Every page still serves a live row with the
/// deletion that cancels it, and the thread window does the same for a live
/// reaction or edit. The channel window and legacy thread page do not look up
/// deletions of reactions and edits. The fixtures store each deletion without
/// soft-deleting its target, the state such a write left.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn torn_deletions_still_cancel_live_rows_and_thread_window_aux() {
    let f = Fixture::new().await;
    let reply = f.reply(0).await;
    let reaction = f.aux(7, &f.root, Some(f.channel)).await;
    let edit = f.aux(40003, &reply, Some(f.channel)).await;
    let root_deletion = f.aux(5, &f.root, None).await;
    let reply_deletion = f.aux(9005, &reply, Some(f.channel)).await;
    let reaction_deletion = f.aux(5, &reaction, None).await;
    let edit_deletion = f.aux(9005, &edit, Some(f.channel)).await;

    let window = json!({"top_level":true,"#h":[f.channel],"kinds":[9],"include_aux":true});
    let legacy = json!({"#h":[f.channel],"#e":[f.root.id.to_hex()],"kinds":[9],
        "depth_limit":2147483647,"include_aux":true});
    // The exact events of each page. A legacy thread page returns its replies,
    // plus the reactions, edits and deletions of the root and the replies.
    for (filter, path, expected) in [
        (
            window,
            "channel window",
            vec![&f.root, &reaction, &root_deletion],
        ),
        (
            legacy,
            "legacy thread",
            vec![&reply, &reaction, &edit, &root_deletion, &reply_deletion],
        ),
        (
            f.filter(),
            "thread window",
            vec![
                &reply,
                &reaction,
                &edit,
                &root_deletion,
                &reply_deletion,
                &reaction_deletion,
                &edit_deletion,
            ],
        ),
    ] {
        let page = f.query(&filter).await;
        let served: BTreeSet<_> = [5, 7, 9, 9005, 40003]
            .into_iter()
            .flat_map(|kind| ids(&page, Some(kind)))
            .map(str::to_owned)
            .collect();
        let expected: BTreeSet<_> = expected.iter().map(|event| event.id.to_hex()).collect();
        assert_eq!(served, expected, "{path}: {page}");
    }
}

/// Both thread aux hops read from one day before the root (always a target;
/// the rows are replies): a reaction and a delete-of-reaction inside that
/// bound come back, ones dated more than a day before it do not. The only
/// reply is two days newer than the root, so anchoring on the replies alone
/// drops the in-bound events. Mutation: drop `since: aux_since` → the
/// out-of-bound events return → RED; drop the root from the bound → the
/// in-bound events vanish → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_window_aux_hops_read_from_a_day_before_the_root() {
    let f = Fixture::new().await;
    let day = 86_400;
    let reply = f.reply(2 * day as usize).await;
    let root_at = f.root.created_at.as_secs();
    let backdated = |kind: u16, target: &Event, at: u64| {
        event(&f.keys, f.channel, kind, "aux", Some(target), at)
    };
    let reaction_in = backdated(7, &f.root, root_at - day + 60);
    let reaction_out = backdated(7, &reply, root_at - day - 60);
    let delete_in = backdated(5, &reaction_in, root_at - day + 120);
    let delete_out = backdated(5, &reaction_in, root_at - day - 120);
    for aux in [&reaction_in, &reaction_out, &delete_in, &delete_out] {
        f.insert_raw(aux).await;
    }
    let page = f.query(&f.filter()).await;
    let all = ids(&page, None);
    let has = |event: &Event| all.contains(&event.id.to_hex().as_str());
    assert!(has(&reply), "window row: {page}");
    assert!(has(&reaction_in), "hop 1 inside the bound: {page}");
    assert!(has(&delete_in), "hop 2 inside the bound: {page}");
    assert!(!has(&reaction_out), "hop 1 past the bound: {page}");
    assert!(!has(&delete_out), "hop 2 past the bound: {page}");
}

/// An ancient root anchors the thread aux bound at its own time, not at the
/// wall clock or its recent replies: a reaction from the root's own time and
/// the deletion of that reaction come back. Mutation: anchor on `Utc::now()`,
/// or drop the root from the bound → both vanish → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_window_aux_bound_follows_an_ancient_root() {
    let f = Fixture::new().await;
    let now = f.root.created_at.as_secs();
    let root_at = now - 60 * 86_400;
    let root = event(&f.keys, f.channel, 9, "ancient root", None, root_at);
    f.insert_raw(&root).await;
    let reply = f.reply_to(&root, "recent reply", now).await;
    let reaction = event(&f.keys, f.channel, 7, "aux", Some(&root), root_at + 60);
    let delete = event(&f.keys, f.channel, 5, "aux", Some(&reaction), root_at + 120);
    f.insert_raw(&reaction).await;
    f.insert_raw(&delete).await;
    let mut filter = f.filter();
    filter["#e"] = json!([root.id.to_hex()]);
    let page = f.query(&filter).await;
    let all = ids(&page, None);
    let has = |event: &Event| all.contains(&event.id.to_hex().as_str());
    assert!(has(&reply), "window row: {page}");
    assert!(has(&reaction), "hop 1 at the root's time: {page}");
    assert!(has(&delete), "hop 2 at the root's time: {page}");
}
