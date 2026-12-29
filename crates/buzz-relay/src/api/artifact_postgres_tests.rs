// Exercises the production HTTP router and ingest gates for artifacts.
use super::postgres_tests::bridge_handler_test_state;
use super::*;
use buzz_db::Scope;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use uuid::Uuid;

struct Fixture {
    state: Arc<crate::state::AppState>,
    pool: sqlx::PgPool,
    host: String,
    community: buzz_core::CommunityId,
    home: Uuid,
    private: Uuid,
    owner: Keys,
    peer: Keys,
}
impl Fixture {
    async fn new() -> Self {
        let state = bridge_handler_test_state()
            .await
            .expect("Postgres and Redis");
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let host = format!("artifact-review-{}.local", Uuid::new_v4());
        state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap();
        state
            .db
            .maintain_partitions(
                1,
                buzz_db::partition::PartitionMaintenancePolicy {
                    create_enabled: true,
                    advance_enabled: false,
                },
            )
            .await
            .unwrap();
        let tenant = crate::tenant::bind_community(&state.db, &host)
            .await
            .unwrap();
        let community = tenant.community();
        let home = Uuid::new_v4();
        let private = Uuid::new_v4();
        let owner = Keys::generate();
        for (id, visibility) in [(home, "open"), (private, "private")] {
            sqlx::query("INSERT INTO channels(community_id,id,name,visibility,channel_type,created_by) VALUES($1,$2,$2::text,$3::channel_visibility,'stream',$4)")
                .bind(community.as_uuid()).bind(id).bind(visibility).bind(owner.public_key().as_bytes().as_slice()).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO channel_members(community_id,channel_id,pubkey,role) VALUES($1,$2,$3,'owner')")
                .bind(community.as_uuid()).bind(id).bind(owner.public_key().as_bytes().as_slice()).execute(&pool).await.unwrap();
        }
        Self {
            state,
            pool,
            host,
            community,
            home,
            private,
            owner,
            peer: Keys::generate(),
        }
    }
    fn revision(&self, id: Uuid, op: &str, prev: Option<&Event>) -> Event {
        self.revision_as(&self.owner, self.home, id, op, prev)
    }
    fn revision_as(
        &self,
        key: &Keys,
        home: Uuid,
        id: Uuid,
        op: &str,
        prev: Option<&Event>,
    ) -> Event {
        let mut tags = vec![
            vec!["ar".into(), "1".into()],
            vec!["d".into(), id.to_string()],
            vec!["h".into(), home.to_string()],
            vec!["type".into(), "buzz.task".into()],
            vec!["op".into(), op.into()],
        ];
        if op != "delete" {
            tags.push(vec!["title".into(), "Review task".into()]);
        }
        if let Some(prev) = prev {
            tags.push(vec!["prev".into(), prev.id.to_hex()]);
        }
        EventBuilder::new(
            Kind::Custom(45010),
            if op == "delete" {
                ""
            } else {
                "review searchable"
            },
        )
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .sign_with_keys(key)
        .unwrap()
    }
    async fn request(&self, path: &str, body: Value) -> (axum::http::StatusCode, Value) {
        self.request_as(&self.owner, path, body).await
    }
    async fn request_as(
        &self,
        key: &Keys,
        path: &str,
        body: Value,
    ) -> (axum::http::StatusCode, Value) {
        use tower::ServiceExt;
        let response = crate::router::build_router(self.state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("host", &self.host)
                    .header("content-type", "application/json")
                    .header("x-pubkey", key.public_key().to_hex())
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    async fn publish(&self, event: &Event) {
        let (status, body) = self.try_publish(event).await;
        assert!(status.is_success(), "{status}: {body}");
        assert_eq!(body["accepted"], true, "{body}");
    }
    async fn try_publish(&self, event: &Event) -> (axum::http::StatusCode, Value) {
        let key = if event.pubkey == self.peer.public_key() {
            &self.peer
        } else {
            &self.owner
        };
        self.request_as(key, "/events", json!(event)).await
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_summaries_use_current_revisions_and_channel_access() {
    let f = Fixture::new().await;
    let task_id = Uuid::new_v4();
    let doc_id = Uuid::new_v4();
    let task = f.revision(task_id, "create", None);
    let doc = EventBuilder::new(Kind::Custom(45010), "a private document body")
        .tags([
            Tag::parse(["ar", "1"]).unwrap(),
            Tag::parse(["d", &doc_id.to_string()]).unwrap(),
            Tag::parse(["h", &f.private.to_string()]).unwrap(),
            Tag::parse(["type", "sample.doc"]).unwrap(),
            Tag::parse(["op", "create"]).unwrap(),
            Tag::parse(["title", "A document"]).unwrap(),
            Tag::parse(["preview", "A short excerpt", ""]).unwrap(),
            Tag::parse(["annotation", "op", "delete"]).unwrap(),
        ])
        .sign_with_keys(&f.owner)
        .unwrap();
    f.publish(&task).await;
    f.publish(&doc).await;

    let query = json!({"artifact":"head","#h":[f.home,f.private],"#d":[task_id,doc_id],"limit":2});
    let filter = json!([{"artifact":"summary","query":query}]);
    let (status, body) = f.request("/query", filter.clone()).await;
    assert!(status.is_success(), "{status}: {body}");
    let rows = body["summaries"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let row = rows
        .iter()
        .find(|row| row["artifactId"] == doc_id.to_string())
        .unwrap();
    assert_eq!(row["artifactType"], "sample.doc");
    assert_eq!(row["revision"], doc.id.to_hex());
    assert_eq!(row["editor"], f.owner.public_key().to_hex());
    assert_eq!(row["title"], "A document");
    assert_eq!(row["preview"], "A short excerpt");
    assert!(row.get("content").is_none() && row.get("sig").is_none());
    let (status, body) = f.request_as(&f.peer, "/query", filter.clone()).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body["summaries"].as_array().unwrap().len(), 1);
    assert_eq!(body["summaries"][0]["artifactId"], task_id.to_string());

    let search = json!([{"artifact":"summary","query":query,"bodyContains":"PRIVATE DOC"}]);
    let (status, body) = f.request_as(&f.peer, "/query", search.clone()).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body["summaries"], json!([]));
    let (status, body) = f.request("/query", search).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body["summaries"].as_array().unwrap().len(), 1);
    assert_eq!(body["summaries"][0]["artifactId"], doc_id.to_string());

    let deletion = f.revision(task_id, "delete", Some(&task));
    f.publish(&deletion).await;
    let (status, body) = f.request("/query", filter).await;
    assert!(status.is_success(), "{status}: {body}");
    let deleted = body["summaries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["artifactId"] == task_id.to_string())
        .unwrap();
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["revision"], deletion.id.to_hex());
    assert_eq!(deleted["previousRevision"], task.id.to_hex());
    assert_eq!(deleted["title"], Value::Null);
    assert_eq!(deleted["preview"], Value::Null);
    let current = json!([{"artifact":"summary","query":{"artifact":"current","#d":[task_id]}}]);
    let (status, body) = f.request("/query", current).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body["summaries"], json!([]));

    let history = json!({"artifact":"history","#h":[f.home],"#d":[task_id],"limit":1});
    let list = json!([{"artifact":"summary","query":history}]);
    let (status, body) = f.request("/query", list).await;
    assert!(status.is_success(), "{status}: {body}");
    let newest = &body["summaries"][0];
    assert_eq!(newest["revision"], deletion.id.to_hex());
    assert_eq!(newest["deleted"], true);
    assert_eq!(newest["title"], Value::Null);
    assert!(newest.get("content").is_none());
    let restored = f.revision(task_id, "restore", Some(&deletion));
    f.publish(&restored).await;
    let page = json!([{"artifact":"summary","query":history,"cursor":newest["cursor"]}]);
    let (status, body) = f.request("/query", page).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body["summaries"][0]["revision"], task.id.to_hex());
    assert_eq!(body["summaries"][0]["deleted"], false);
    assert_eq!(body["summaries"][0]["title"], "Review task");

    let private_history = json!([{"artifact":"summary","query":{
        "artifact":"history","#h":[f.private],"#d":[doc_id]}}]);
    let (status, body) = f.request("/query", private_history.clone()).await;
    assert!(status.is_success(), "{status}: {body}");
    let live = &body["summaries"][0];
    assert_eq!(live["revision"], doc.id.to_hex());
    assert_eq!(live["deleted"], false);
    assert_eq!(live["title"], "A document");
    assert_eq!(live["preview"], Value::Null);
    let (status, body) = f.request_as(&f.peer, "/query", private_history).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body["summaries"], json!([]));
    let selected = json!([{"kinds":[45010],"#h":[f.private],"ids":[doc.id.to_hex()],"limit":1}]);
    let (status, body) = f.request("/query", selected.clone()).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body[0]["content"], "a private document body");
    let (status, body) = f.request_as(&f.peer, "/query", selected).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body, json!([]));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_summary_rejects_invalid_requests() {
    let f = Fixture::new().await;
    let id = Uuid::new_v4();
    let home = f.home;
    let current = json!({"artifact":"current","#h":[home],"#d":[id]});
    let history = json!({"artifact":"history","#h":[home],"#d":[id]});
    let invalid = [
        ("/count", json!({"artifact":"summary","query":current})),
        (
            "/query",
            json!({"artifact":"summary","query":{"artifact":"current","limit":101}}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":current,"extra":true}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":{"artifact":"history","#d":[id]}}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":{"artifact":"history","#h":[home,f.private],"#d":[id]}}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":{"artifact":"history","#h":[home],"#d":[id.simple().to_string()]}}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":{"artifact":"history","#h":[home],"#d":[id],"offset":1}}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":current,"cursor":"invalid"}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":history,"cursor":"invalid"}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":history,"cursor":format!("-1:{}", "0".repeat(64))}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":history,"bodyContains":"text"}),
        ),
        (
            "/query",
            json!({"artifact":"summary","query":{"artifact":"current","#d":[id]},"bodyContains":"text"}),
        ),
    ];
    for (path, filter) in invalid {
        let (status, body) = f.request(path, json!([&filter])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {filter}: {body}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_summary_requires_one_nonempty_bounded_preview() {
    let f = Fixture::new().await;
    let bounded = "é".repeat(256);
    let oversized = "é".repeat(257);
    let cases = [
        (vec![vec!["preview", bounded.as_str(), ""]], json!(bounded)),
        (vec![vec!["preview", "", ""]], Value::Null),
        (vec![vec!["preview", oversized.as_str(), ""]], Value::Null),
        (
            vec![vec!["preview", "First", ""], vec!["preview", "Second", ""]],
            Value::Null,
        ),
        (vec![vec!["preview", "Text"]], Value::Null),
        (vec![vec!["preview", "Text", "", "extra"]], Value::Null),
    ];
    for (preview_tags, expected) in cases {
        let id = Uuid::new_v4();
        let tags = [
            Tag::parse(["ar", "1"]).unwrap(),
            Tag::parse(["d", &id.to_string()]).unwrap(),
            Tag::parse(["h", &f.home.to_string()]).unwrap(),
            Tag::parse(["type", "sample.doc"]).unwrap(),
            Tag::parse(["op", "create"]).unwrap(),
            Tag::parse(["title", "A document"]).unwrap(),
        ];
        let revision = EventBuilder::new(Kind::Custom(45010), "A document body")
            .tags(
                tags.into_iter()
                    .chain(preview_tags.into_iter().map(|tag| Tag::parse(tag).unwrap())),
            )
            .sign_with_keys(&f.owner)
            .unwrap();
        f.publish(&revision).await;
        let filter = json!([{"artifact":"summary","query":{"artifact":"current","#d":[id]}}]);
        let (status, body) = f.request("/query", filter).await;
        assert!(status.is_success(), "{status}: {body}");
        assert_eq!(body["summaries"][0]["revision"], revision.id.to_hex());
        assert_eq!(body["summaries"][0]["preview"], expected);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_summary_omits_a_preview_carried_forward_by_an_older_editor() {
    let f = Fixture::new().await;
    let id = Uuid::new_v4();
    let id_tag = id.to_string();
    let home = f.home.to_string();
    let revision = |content: &str, previous: Option<&Event>, preview: Tag| {
        let mut tags = vec![
            Tag::parse(["ar", "1"]).unwrap(),
            Tag::parse(["d", &id_tag]).unwrap(),
            Tag::parse(["h", &home]).unwrap(),
            Tag::parse(["type", "sample.doc"]).unwrap(),
            Tag::parse(["title", "Field notes"]).unwrap(),
            preview,
        ];
        if let Some(previous) = previous {
            tags.push(Tag::parse(["op", "update"]).unwrap());
            tags.push(Tag::parse(["prev", &previous.id.to_hex()]).unwrap());
        } else {
            tags.push(Tag::parse(["op", "create"]).unwrap());
        }
        EventBuilder::new(Kind::Custom(45010), content)
            .tags(tags)
            .sign_with_keys(&f.owner)
            .unwrap()
    };
    let original_preview = Tag::parse(["preview", "Meet at the gate", ""]).unwrap();
    let original = revision("Meet at the gate", None, original_preview.clone());
    let older_edit = revision("Meet by the river", Some(&original), original_preview);
    let refreshed_preview =
        Tag::parse(["preview", "Meet at the bridge", &older_edit.id.to_hex()]).unwrap();
    let newer_edit = revision("Meet at the bridge", Some(&older_edit), refreshed_preview);
    let filter = json!([{"artifact":"summary","query":{"artifact":"current","#d":[id]}}]);
    for (event, expected) in [
        (original, json!("Meet at the gate")),
        (older_edit, Value::Null),
        (newer_edit, json!("Meet at the bridge")),
    ] {
        f.publish(&event).await;
        let (status, body) = f.request("/query", filter.clone()).await;
        assert!(status.is_success(), "{status}: {body}");
        assert_eq!(body["summaries"][0]["revision"], event.id.to_hex());
        assert_eq!(body["summaries"][0]["preview"], expected);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn project_filter_survives_artifact_query_hook() {
    let f = Fixture::new().await;
    let home = f.home.to_string();
    // 30621 projects and 30617 repositories bind a channel via `buzz-channel`.
    for kind in [30621u16, 30617] {
        let event = |tag: &[&str], at: u64| {
            EventBuilder::new(Kind::Custom(kind), "")
                .tags([
                    Tag::parse(["d", &Uuid::new_v4().to_string()]).unwrap(),
                    Tag::parse(tag.iter().copied()).unwrap(),
                ])
                .custom_created_at(nostr::Timestamp::from(at))
                .sign_with_keys(&f.owner)
                .unwrap()
        };
        let now = nostr::Timestamp::now().as_secs();
        let bound = event(&["buzz-channel", &home], now - 10);
        // Newer, unbound: `buzz-channel` and the wanted id sit in an unrelated tag.
        let decoy = event(&["x", "buzz-channel", &home], now);
        for e in [&bound, &decoy] {
            f.state
                .db
                .insert_event(Scope::Home(f.community), e)
                .await
                .unwrap();
        }
        let filter = json!([{"kinds":[kind],"#buzz-channel":[f.home],"limit":1}]);
        let (status, body) = f.request("/query", filter.clone()).await;
        assert!(status.is_success(), "{kind} {status}: {body}");
        assert_eq!(body.as_array().unwrap().len(), 1, "{kind}: {body}");
        assert_eq!(body[0]["id"], bound.id.to_hex(), "{kind}: {body}");
        let (status, body) = f.request("/count", filter).await;
        assert!(status.is_success(), "{kind} {status}: {body}");
        assert_eq!(body["count"], 1, "{kind}: {body}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn count_honors_buzz_channel_filter() {
    let f = Fixture::new().await;
    // Two projects bound to `home`, one bound to `private`, all stored in
    // `home` so the explicit `#h` scope alone would count all three.
    for channel in [f.home, f.home, f.private] {
        let event = EventBuilder::new(Kind::Custom(30621), "")
            .tags([
                Tag::parse(["d", &Uuid::new_v4().to_string()]).unwrap(),
                Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
                Tag::parse(["t", "proj"]).unwrap(),
            ])
            .sign_with_keys(&f.owner)
            .unwrap();
        f.state
            .db
            .insert_event(Scope::Channel(f.community, f.home), &event)
            .await
            .unwrap();
    }
    for filter in [
        // Fast COUNT over the reader's accessible channels.
        json!([{"kinds":[30621],"#buzz-channel":[f.home]}]),
        // Fast COUNT on the explicit-channel path.
        json!([{"kinds":[30621],"#h":[f.home],"#buzz-channel":[f.home]}]),
        // `#t` is not fully pushable, forcing the per-event fallback on both paths.
        json!([{"kinds":[30621],"#t":["proj"],"#buzz-channel":[f.home]}]),
        json!([{"kinds":[30621],"#h":[f.home],"#t":["proj"],"#buzz-channel":[f.home]}]),
    ] {
        let (status, body) = f.request("/query", filter.clone()).await;
        assert!(status.is_success(), "{filter} {status}: {body}");
        assert_eq!(body.as_array().unwrap().len(), 2, "{filter}: {body}");
        let (status, body) = f.request("/count", filter.clone()).await;
        assert!(status.is_success(), "{filter} {status}: {body}");
        assert_eq!(body["count"], 2, "{filter}: {body}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unsupported_predicates_fail_explicitly() {
    let f = Fixture::new().await;
    let create = f.revision(Uuid::new_v4(), "create", None);
    f.publish(&create).await;
    let (status, body) = f.request("/query", json!([{"ids":[create.id]}])).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body[0]["id"], create.id.to_hex());
    // A readable artifact must not match a predicate it does not carry.
    for path in ["/query", "/count"] {
        for filter in [
            json!({"ids":[create.id],"#project":["P"]}),
            json!({"artifact":"current","#assignee":[]}),
        ] {
            let (status, body) = f.request(path, json!([filter])).await;
            assert_eq!(
                status,
                axum::http::StatusCode::BAD_REQUEST,
                "{filter}: {body}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn lifecycle_routes_duplicate_replay_delete_and_redaction() {
    let f = Fixture::new().await;
    let d = Uuid::new_v4();
    let create = f.revision(d, "create", None);
    f.publish(&create).await;
    let update = f.revision(d, "update", Some(&create));
    f.publish(&update).await;
    f.publish(&create).await;
    // The production ingest duplicate path must precede timestamp freshness.
    let old = EventBuilder::new(Kind::Custom(45010), "old")
        .tags(create.tags.iter().cloned())
        .custom_created_at(nostr::Timestamp::from(1))
        .sign_with_keys(&f.owner)
        .unwrap();
    sqlx::query(
        "INSERT INTO artifact_revisions(community_id,event_id,artifact_id) VALUES($1,$2,$3)",
    )
    .bind(f.community.as_uuid())
    .bind(old.id.as_bytes().as_slice())
    .bind(Uuid::new_v4())
    .execute(&f.pool)
    .await
    .unwrap();
    f.publish(&old).await;
    let delete = f.revision(d, "delete", Some(&update));
    f.publish(&delete).await;
    // WebSocket replay's production filter-to-query and store seams.
    let filter = serde_json::from_value(json!({"kinds":[45010],"#h":[f.home],"since":0})).unwrap();
    let query = crate::handlers::req::build_event_query_from_filter(
        &filter,
        &f.owner.public_key().to_bytes(),
        None,
        &f.state,
        f.community,
    )
    .await;
    let replay = f
        .state
        .db
        .query_events(query.scope(), &query)
        .await
        .unwrap();
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].event.id, delete.id);
    for path in ["/query", "/count"] {
        let (status, body) = f
            .request(path, json!([{"artifact":"current","#d":[d]}]))
            .await;
        assert!(status.is_success(), "{body}");
        if path == "/query" {
            assert_eq!(body, json!([]));
        } else {
            assert_eq!(body["count"], 0);
        }
    }
    // Multi-character predicates are never silently dropped on the generic path.
    let (status, _) = f
        .request("/query", json!([{"kinds":[45010],"#project":["p"]}]))
        .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    let (_, search) = f
        .request(
            "/query",
            json!([{"kinds":[9],"search":"review searchable","#h":[f.home]}]),
        )
        .await;
    assert_eq!(search, json!([]));
    let restore = f.revision(d, "restore", Some(&delete));
    f.publish(&restore).await;
    let command = |kind| {
        EventBuilder::new(Kind::Custom(kind), "")
            .tags([
                Tag::parse(["e", &restore.id.to_hex()]).unwrap(),
                Tag::parse(["h", &f.home.to_string()]).unwrap(),
            ])
            .sign_with_keys(&f.owner)
            .unwrap()
    };
    let (status, body) = f.request("/events", json!(command(5))).await;
    assert!(!status.is_success(), "{body}");
    assert!(
        body.to_string()
            .contains("artifacts cannot be deleted with kind 5"),
        "{body}"
    );
    // Redaction is the ordinary 9005 removal; the head stays editable.
    f.publish(&command(9005)).await;
    let current = json!([{"artifact":"current","#d":[d]}]);
    let (_, body) = f.request("/query", current.clone()).await;
    assert_eq!(body, json!([]));
    let (_, body) = f
        .request("/count", json!([{"artifact":"history","#d":[d]}]))
        .await;
    assert_eq!(body["count"], 3);
    let edit = f.revision(d, "update", Some(&restore));
    f.publish(&edit).await;
    let (_, body) = f.request("/query", current).await;
    assert_eq!(body[0]["id"], edit.id.to_hex());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn writes_use_channel_gates_for_home_and_move_source() {
    let f = Fixture::new().await;
    let d = Uuid::new_v4();
    let create = f.revision(d, "create", None);
    f.publish(&create).await;
    // Open-channel nonmembers may edit, as they may post kind 9.
    let peer_edit = f.revision_as(&f.peer, f.home, d, "update", Some(&create));
    f.publish(&peer_edit).await;
    let other = f.revision_as(&f.peer, f.private, Uuid::new_v4(), "create", None);
    let (status, body) = f.try_publish(&other).await;
    assert!(!status.is_success() || body["accepted"] == false, "{body}");
    let moved = f.revision_as(&f.owner, f.private, d, "move", Some(&peer_edit));
    f.publish(&moved).await;
    let (_, removals) = f
        .request("/query", json!([{"kinds":[45011],"#h":[f.home]}]))
        .await;
    assert_eq!(removals.as_array().unwrap().len(), 1, "{removals}");
    assert!(!removals.to_string().contains(&f.private.to_string()));
    // The marker names only the source-readable revision it replaced.
    assert!(removals[0]["tags"]
        .as_array()
        .unwrap()
        .contains(&json!(["prev", peer_edit.id.to_hex()])));
    // An unwritable source answers exactly like a move of a missing artifact.
    let missing_move =
        |key: &Keys| f.revision_as(key, f.home, Uuid::new_v4(), "move", Some(&moved));
    let (status, body) = f.try_publish(&missing_move(&f.peer)).await;
    let peer_missing = (status, without_event_id(body));
    assert!(!peer_missing.0.is_success(), "{peer_missing:?}");
    // The peer can write the destination but not the private source.
    let back = f.revision_as(&f.peer, f.home, d, "move", Some(&moved));
    let (status, body) = f.try_publish(&back).await;
    assert_eq!((status, without_event_id(body)), peer_missing);
    sqlx::query("UPDATE channels SET archived_at=now() WHERE community_id=$1 AND id=$2")
        .bind(f.community.as_uuid())
        .bind(f.private)
        .execute(&f.pool)
        .await
        .unwrap();
    let (status, body) = f.try_publish(&missing_move(&f.owner)).await;
    let owner_missing = (status, without_event_id(body));
    assert!(!owner_missing.0.is_success(), "{owner_missing:?}");
    let archived_source = f.revision_as(&f.owner, f.home, d, "move", Some(&moved));
    let (status, body) = f.try_publish(&archived_source).await;
    assert_eq!((status, without_event_id(body)), owner_missing);
}

/// A nonmember of an open system channel may edit, delete and restore its
/// artifact in place, but may not take it out or add another beside it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn system_channel_artifacts_enter_by_members_and_leave_by_admins() {
    let f = Fixture::new().await;
    let system = Uuid::new_v4();
    let peer_private = Uuid::new_v4();
    for (id, kind, visibility, owner) in [
        (system, "system", "open", &f.owner),
        (peer_private, "stream", "private", &f.peer),
    ] {
        sqlx::query("INSERT INTO channels(community_id,id,name,visibility,channel_type,created_by) VALUES($1,$2,$2::text,$3::channel_visibility,$4::channel_type,$5)")
            .bind(f.community.as_uuid()).bind(id).bind(visibility).bind(kind).bind(owner.public_key().as_bytes().as_slice()).execute(&f.pool).await.unwrap();
        sqlx::query("INSERT INTO channel_members(community_id,channel_id,pubkey,role) VALUES($1,$2,$3,'owner')")
            .bind(f.community.as_uuid()).bind(id).bind(owner.public_key().as_bytes().as_slice()).execute(&f.pool).await.unwrap();
    }
    let refused = |(status, body): (axum::http::StatusCode, Value), reason: &str| {
        assert!(!status.is_success(), "{status}: {body}");
        assert!(body.to_string().contains(reason), "{body}");
    };
    const ARRIVAL: &str = "restricted: only members can add artifacts to this channel";
    const MOVE_OUT: &str =
        "restricted: only owners and admins can move artifacts out of this channel";

    let d = Uuid::new_v4();
    let create = f.revision_as(&f.owner, system, d, "create", None);
    f.publish(&create).await;
    let edit = f.revision_as(&f.peer, system, d, "update", Some(&create));
    f.publish(&edit).await;
    let trash = f.revision_as(&f.peer, system, d, "delete", Some(&edit));
    f.publish(&trash).await;
    let head = f.revision_as(&f.peer, system, d, "restore", Some(&trash));
    f.publish(&head).await;

    // Neither a create nor a move from the nonmember's own channel gets in.
    let second = f.revision_as(&f.peer, system, Uuid::new_v4(), "create", None);
    refused(f.try_publish(&second).await, ARRIVAL);
    let own = Uuid::new_v4();
    let own_create = f.revision_as(&f.peer, peer_private, own, "create", None);
    f.publish(&own_create).await;
    let arrive = f.revision_as(&f.peer, system, own, "move", Some(&own_create));
    refused(f.try_publish(&arrive).await, ARRIVAL);

    let take = f.revision_as(&f.peer, peer_private, d, "move", Some(&head));
    refused(f.try_publish(&take).await, MOVE_OUT);
    let set_role = |role: &'static str| {
        let (pool, community, peer) = (f.pool.clone(), f.community, f.peer.public_key());
        let state = f.state.clone();
        async move {
            sqlx::query("INSERT INTO channel_members(community_id,channel_id,pubkey,role) VALUES($1,$2,$3,$4::member_role) ON CONFLICT (community_id,channel_id,pubkey) DO UPDATE SET role=EXCLUDED.role")
                .bind(community.as_uuid()).bind(system).bind(peer.as_bytes().as_slice()).bind(role).execute(&pool).await.unwrap();
            state
                .membership_cache
                .seed_member((community, system, peer.to_bytes().to_vec()), true);
        }
    };
    // A member adds artifacts but still cannot take one out.
    set_role("member").await;
    f.publish(&second).await;
    f.publish(&arrive).await;
    refused(f.try_publish(&take).await, MOVE_OUT);
    set_role("admin").await;
    f.publish(&take).await;
}

/// Drop the per-event id so rejections of different events compare exactly.
fn without_event_id(mut body: Value) -> Value {
    if let Some(object) = body.as_object_mut() {
        object.remove("event_id");
    }
    body
}

/// Re-sign an artifact revision with extra tags and an explicit timestamp.
fn resign(event: &Event, key: &Keys, extra: &[[&str; 2]], created_at: u64) -> Event {
    EventBuilder::new(event.kind, event.content.clone())
        .tags(
            event
                .tags
                .iter()
                .cloned()
                .chain(extra.iter().map(|t| Tag::parse(*t).unwrap())),
        )
        .custom_created_at(nostr::Timestamp::from(created_at))
        .sign_with_keys(key)
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn generic_p_reads_find_mentioned_artifacts() {
    let f = Fixture::new().await;
    let tagged = f.peer.public_key().to_hex();
    let create = f.revision(Uuid::new_v4(), "create", None);
    let create = resign(
        &create,
        &f.owner,
        &[["p", &tagged]],
        create.created_at.as_secs(),
    );
    f.publish(&create).await;
    let filter = json!([{"kinds":[45010],"#h":[f.home],"#p":[tagged]}]);
    let (status, body) = f.request("/query", filter.clone()).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body.as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body[0]["id"], create.id.to_hex());
    let (status, body) = f.request("/count", filter).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(body["count"], 1, "{body}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn generic_d_lookup_matches_before_limit() {
    let f = Fixture::new().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let now = nostr::Timestamp::now().as_secs();
    // Kindless reads are p-gated to the reader, so every row tags the peer.
    let reader = f.peer.public_key().to_hex();
    let tag_reader = [["p", reader.as_str()]];
    let older = resign(
        &f.revision(a, "create", None),
        &f.owner,
        &tag_reader,
        now - 60,
    );
    f.publish(&older).await;
    let newer = resign(&f.revision(b, "create", None), &f.owner, &tag_reader, now);
    f.publish(&newer).await;
    for filter in [
        json!([{"kinds":[45010],"#h":[f.home],"#d":[a],"limit":1}]),
        json!([{"kinds":[45010,45011],"#h":[f.home],"#d":[a],"limit":1}]),
        json!([{"#h":[f.home],"#p":[reader],"#d":[a],"limit":1}]),
    ] {
        let (status, body) = f.request_as(&f.peer, "/query", filter.clone()).await;
        assert!(status.is_success(), "{status}: {body}");
        assert_eq!(body.as_array().unwrap().len(), 1, "{filter}: {body}");
        assert_eq!(body[0]["id"], older.id.to_hex(), "{filter}");
        let (status, body) = f.request_as(&f.peer, "/count", filter.clone()).await;
        assert!(status.is_success(), "{status}: {body}");
        assert_eq!(body["count"], 1, "{filter}: {body}");
    }

    // Non-artifact rows still reach the generic `#d` post-filter.
    let message = EventBuilder::new(Kind::Custom(9), "d-tagged chat")
        .tags([
            Tag::parse(["h", &f.home.to_string()]).unwrap(),
            Tag::parse(["d", &a.to_string()]).unwrap(),
            Tag::parse(["p", &reader]).unwrap(),
        ])
        .sign_with_keys(&f.owner)
        .unwrap();
    f.publish(&message).await;
    let filter = json!([{"#h":[f.home],"#p":[reader],"#d":[a]}]);
    let (status, body) = f.request_as(&f.peer, "/query", filter).await;
    assert!(status.is_success(), "{status}: {body}");
    let mut ids: Vec<_> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    let mut expected = vec![older.id.to_hex(), message.id.to_hex()];
    expected.sort();
    assert_eq!(ids, expected, "{body}");
}

#[path = "artifact_postgres_tests/sync_postgres_tests.rs"]
mod sync_postgres_tests;
