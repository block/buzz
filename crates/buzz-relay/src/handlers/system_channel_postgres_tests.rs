//! Postgres-backed end-to-end tests for system channels: every read path
//! that does not name a system channel leaves it out, and naming it reads it
//! under the ordinary rules (member, or open channel).

use buzz_db::Scope;
use std::sync::Arc;

use buzz_core::TenantContext;
use buzz_db::event::EventQuery;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use uuid::Uuid;

use super::group_state_postgres_tests::{create_channel, edit_channel, http_auth, test_conn};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

pub(super) struct Fixture {
    pub(super) state: Arc<AppState>,
    pub(super) tenant: TenantContext,
    pub(super) host: String,
}

pub(super) async fn fixture() -> Fixture {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let host = format!("system-channels-{}.local", Uuid::new_v4().simple());
    let community = state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .expect("ensure community")
        .id;
    let tenant = TenantContext::resolved(community, &host);
    Fixture {
        state,
        tenant,
        host,
    }
}

/// Ingest an event that `keys` signs and return its ID.
pub(super) async fn publish(
    f: &Fixture,
    keys: &Keys,
    kind: u16,
    content: &str,
    tags: &[&[&str]],
) -> String {
    let tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).unwrap())
        .collect();
    let event = EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign");
    let id = event.id.to_hex();
    let result = ingest_event(&f.state, &f.tenant, event, http_auth(keys))
        .await
        .unwrap_or_else(|error| panic!("ingest kind:{kind}: {error:?}"));
    assert!(result.accepted, "kind:{kind} refused: {}", result.message);
    id
}

/// The current relay-signed group-state event ID of `kind` for `channel`.
async fn group_state_id(f: &Fixture, channel: Uuid, kind: i32) -> String {
    f.state
        .db
        .query_events(
            Scope::Community(f.tenant.community()),
            &EventQuery {
                kinds: Some(vec![kind]),
                d_tag: Some(channel.to_string()),
                limit: Some(1),
                ..EventQuery::for_community(f.tenant.community())
            },
        )
        .await
        .expect("query group state")
        .first()
        .unwrap_or_else(|| panic!("no kind:{kind} for {channel}"))
        .event
        .id
        .to_hex()
}

/// Run one historical REQ and return the event IDs sent before EOSE. A
/// CLOSED reply counts as no events.
pub(super) async fn req(f: &Fixture, reader: &Keys, filter: Value) -> Vec<String> {
    req_all(f, reader, json!([filter])).await
}

/// [`req`] with several filters in one REQ.
async fn req_all(f: &Fixture, reader: &Keys, filters: Value) -> Vec<String> {
    req_all_scoped(f, reader, filters, None).await
}

/// A test connection for `reader`, scoped to `channels` like a token when
/// given.
fn scoped_conn(
    f: &Fixture,
    reader: &Keys,
    channels: Option<Vec<Uuid>>,
) -> (
    Arc<crate::connection::ConnectionState>,
    tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) {
    let (conn, rx) = test_conn(&f.tenant, reader);
    if channels.is_some() {
        let mut auth = conn.auth_state.lock().expect("auth state");
        let crate::connection::AuthState::Authenticated(ctx) = &mut *auth else {
            panic!("test connection is authenticated");
        };
        ctx.channel_ids = channels;
    }
    (conn, rx)
}

/// [`req_all`] on a connection scoped to `channels` when given.
async fn req_all_scoped(
    f: &Fixture,
    reader: &Keys,
    filters: Value,
    channels: Option<Vec<Uuid>>,
) -> Vec<String> {
    let (conn, mut rx) = scoped_conn(f, reader, channels);
    let filters: Vec<nostr::Filter> = serde_json::from_value(filters).expect("filters");
    let before = vec![None; filters.len()];
    crate::handlers::req::handle_req("s".into(), filters, before, conn, f.state.clone()).await;
    let mut ids = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: Value = serde_json::from_str(&text).expect("relay frame");
        match message[0].as_str() {
            Some("EVENT") => ids.push(message[2]["id"].as_str().expect("id").to_owned()),
            Some("EOSE") | Some("CLOSED") => return ids,
            other => panic!("unexpected frame {other:?}: {text}"),
        }
    }
    panic!("no EOSE; events so far: {ids:?}");
}

/// Run one WebSocket COUNT and return the count. A CLOSED reply counts as 0.
pub(super) async fn count(f: &Fixture, reader: &Keys, filter: Value) -> u64 {
    count_all(f, reader, json!([filter])).await
}

/// [`count`] with several filters in one COUNT.
async fn count_all(f: &Fixture, reader: &Keys, filters: Value) -> u64 {
    count_all_scoped(f, reader, filters, None).await
}

/// [`count_all`] on a connection scoped to `channels` when given.
async fn count_all_scoped(
    f: &Fixture,
    reader: &Keys,
    filters: Value,
    channels: Option<Vec<Uuid>>,
) -> u64 {
    let (conn, mut rx) = scoped_conn(f, reader, channels);
    let filters: Vec<nostr::Filter> = serde_json::from_value(filters).expect("filters");
    crate::handlers::count::handle_count("c".into(), filters, conn, f.state.clone()).await;
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: Value = serde_json::from_str(&text).expect("relay frame");
        match message[0].as_str() {
            Some("COUNT") => return message[2]["count"].as_u64().expect("count"),
            Some("CLOSED") => return 0,
            other => panic!("unexpected frame {other:?}: {text}"),
        }
    }
    panic!("no COUNT reply");
}

/// POST `filters` to an HTTP bridge route as `reader`. Returns the JSON body
/// of a 200, or `None` for a refusal.
pub(super) async fn bridge(
    f: &Fixture,
    reader: &Keys,
    path: &str,
    filters: Value,
) -> Option<Value> {
    use axum::body::Body;
    use axum::http::{header, Request};
    use tower::ServiceExt;

    let response = crate::router::build_router(f.state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::HOST, &f.host)
                .header("x-pubkey", reader.public_key().to_hex())
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&filters).unwrap()))
                .expect("request"),
        )
        .await
        .expect("router");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    if status.is_success() {
        Some(serde_json::from_slice(&body).expect("json body"))
    } else {
        assert!(
            status.is_client_error(),
            "{path}: {status} {}",
            String::from_utf8_lossy(&body)
        );
        None
    }
}

pub(super) fn bridge_ids(body: Option<Value>) -> Vec<String> {
    let Some(body) = body else {
        return Vec::new();
    };
    let events = body
        .as_array()
        .or_else(|| body["events"].as_array())
        .unwrap_or_else(|| panic!("bridge query body: {body}"));
    events
        .iter()
        .map(|event| event["id"].as_str().expect("id").to_owned())
        .collect()
}

pub(super) fn bridge_count(body: Option<Value>) -> u64 {
    body.map_or(0, |body| {
        body["count"]
            .as_u64()
            .unwrap_or_else(|| panic!("bridge count body: {body}"))
    })
}

pub(super) fn sorted<T: Ord>(mut ids: Vec<T>) -> Vec<T> {
    ids.sort();
    ids
}

/// The relay leaves system channels out of every read that does not name
/// them, and a read that names one follows the ordinary rules.
/// Mutation: drop `channel_type <> 'system'` from either half of
/// `get_accessible_channel_ids` → RED (implicit reads list them). Drop the
/// named-channel scope → RED (members cannot read their own system channel).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn system_channels_are_read_only_by_name() {
    let f = fixture().await;
    let owner = Keys::generate();
    let outsider = Keys::generate();

    let private = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    let open = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &owner,
        open,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the system channel");
    let ordinary = create_channel(&f.state, &f.tenant, &owner, &[]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &owner,
        ordinary,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the ordinary channel");

    let word = format!("needle{}", Uuid::new_v4().simple());
    let mut message = std::collections::HashMap::new();
    for channel in [private, open, ordinary] {
        let id = publish(&f, &owner, 9, &word, &[&["h", &channel.to_string()]]).await;
        message.insert(channel, id);
    }
    let ordinary_message = vec![message[&ordinary].clone()];

    for reader in [&owner, &outsider] {
        let who = if std::ptr::eq(reader, &owner) {
            "member"
        } else {
            "outsider"
        };

        // Implicit scope: no channel named.
        assert_eq!(
            req(&f, reader, json!({"kinds": [9]})).await,
            ordinary_message,
            "{who}: REQ without #h"
        );
        assert_eq!(
            req(&f, reader, json!({"kinds": [9], "search": word})).await,
            ordinary_message,
            "{who}: NIP-50 search"
        );
        assert_eq!(
            count(&f, reader, json!({"kinds": [9]})).await,
            1,
            "{who}: COUNT"
        );
        assert_eq!(
            bridge_ids(bridge(&f, reader, "/query", json!([{"kinds": [9]}])).await),
            ordinary_message,
            "{who}: bridge /query"
        );
        assert_eq!(
            bridge_ids(
                bridge(
                    &f,
                    reader,
                    "/query",
                    json!([{"kinds": [9], "search": word}])
                )
                .await
            ),
            ordinary_message,
            "{who}: bridge search"
        );
        assert_eq!(
            bridge_count(bridge(&f, reader, "/count", json!([{"kinds": [9]}])).await),
            1,
            "{who}: bridge /count"
        );
        assert_eq!(
            req(&f, reader, json!({"kinds": [39000]})).await,
            vec![group_state_id(&f, ordinary, 39000).await],
            "{who}: channel list"
        );

        // Named scope: member, or the channel is open.
        for (channel, readable) in [(private, std::ptr::eq(reader, &owner)), (open, true)] {
            let h = channel.to_string();
            let expected_message = if readable {
                vec![message[&channel].clone()]
            } else {
                Vec::new()
            };
            let expected_count = u64::from(readable);
            assert_eq!(
                req(&f, reader, json!({"kinds": [9], "#h": [h]})).await,
                expected_message,
                "{who}: REQ #h {channel}"
            );
            assert_eq!(
                count(&f, reader, json!({"kinds": [9], "#h": [h]})).await,
                expected_count,
                "{who}: COUNT #h {channel}"
            );
            assert_eq!(
                bridge_ids(bridge(&f, reader, "/query", json!([{"kinds": [9], "#h": [h]}])).await),
                expected_message,
                "{who}: bridge /query #h {channel}"
            );
            assert_eq!(
                bridge_count(
                    bridge(&f, reader, "/count", json!([{"kinds": [9], "#h": [h]}])).await
                ),
                expected_count,
                "{who}: bridge /count #h {channel}"
            );
            assert_eq!(
                req(&f, reader, json!({"kinds": [9], "#h": [h], "search": word})).await,
                expected_message,
                "{who}: search #h {channel}"
            );
            let expected_metadata = if readable {
                vec![group_state_id(&f, channel, 39000).await]
            } else {
                Vec::new()
            };
            assert_eq!(
                req(&f, reader, json!({"kinds": [39000], "#d": [h]})).await,
                expected_metadata,
                "{who}: metadata #d {channel}"
            );
        }
    }

    // The member's own channel list (kind:39002 #p:[me]) leaves them out.
    assert_eq!(
        req(
            &f,
            &owner,
            json!({"kinds": [39002], "#p": [owner.public_key().to_hex()]})
        )
        .await,
        vec![group_state_id(&f, ordinary, 39002).await],
        "member list by #p"
    );
}

/// A reader can join a private system channel after the request loads its
/// readable system channels and before it re-checks a named channel. The
/// re-check then confirms membership. The channel must stay in the scope of
/// the filter that names it, not the request-wide implicit set, so a sibling
/// filter that never names it cannot read it.
/// Mutation: drop `keep_repaired_named_only_channels_named` from
/// `repair_requested_channel_access` → RED (the sibling filter's scope gets
/// the channel).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_system_channel_joined_mid_request_stays_in_its_named_filter() {
    let f = fixture().await;
    let owner = Keys::generate();
    let system = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    let ordinary = create_channel(&f.state, &f.tenant, &owner, &[]).await;

    let filters: Vec<nostr::Filter> = serde_json::from_value(json!([
        {"kinds": [9], "#h": [system.to_string()]},
        {"kinds": [39000]},
    ]))
    .expect("filters");
    let mut implicit = f
        .state
        .db
        .get_accessible_channel_ids(Scope::User(f.tenant.community(), owner.public_key()))
        .await
        .expect("implicit channels");
    assert_eq!(implicit, [ordinary]);
    // The request's system-channel lookup ran before the join.
    let mut named_only = crate::handlers::system_channels::NamedOnlyChannels::default();

    crate::api::bridge::repair_requested_channel_access(
        &f.state,
        &f.tenant,
        &filters,
        &owner.public_key().to_bytes(),
        &mut implicit,
        &mut named_only,
    )
    .await
    .expect("repair");

    assert_eq!(implicit, [ordinary], "implicit set stays ordinary");
    assert_eq!(named_only.ids(), [system]);
    let scope = |filter| {
        crate::handlers::system_channels::filter_channel_scope(filter, &implicit, &named_only)
            .into_owned()
    };
    assert_eq!(scope(&filters[0]), [ordinary, system], "naming filter");
    assert_eq!(scope(&filters[1]), [ordinary], "sibling filter");
}

/// A [`Fixture`] on a migrated scratch database with a `future_type` value in
/// `channel_type`, as a later migration would add, so the shared test
/// database keeps its schema.
struct LaterTypeFixture {
    f: Fixture,
    pool: sqlx::PgPool,
    admin: sqlx::PgPool,
    name: String,
}

impl LaterTypeFixture {
    async fn new() -> Self {
        let url = crate::test_support::database_url();
        let admin = sqlx::PgPool::connect(&url).await.expect("connect admin");
        let name = format!("later_type_{}", Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .expect("create scratch db");
        let scratch_url = format!("{}/{name}", &url[..url.rfind('/').expect("db url path")]);
        let pool = sqlx::PgPool::connect(&scratch_url)
            .await
            .expect("connect scratch db");
        buzz_db::migration::run_migrations(&pool)
            .await
            .expect("migrate scratch db");
        sqlx::query("ALTER TYPE channel_type ADD VALUE 'future_type'")
            .execute(&pool)
            .await
            .expect("add future channel type");
        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state_on(&scratch_url)
            .await
            .expect("scratch Postgres and local Redis");
        let host = format!("later-type-{}.local", Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = TenantContext::resolved(community, &host);
        Self {
            f: Fixture {
                state,
                tenant,
                host,
            },
            pool,
            admin,
            name,
        }
    }

    /// Give `channel` the later type, and drop cached access sets built
    /// while it was a stream.
    async fn retype(&self, channel: Uuid) {
        sqlx::query("UPDATE channels SET channel_type = 'future_type' WHERE id = $1")
            .bind(channel)
            .execute(&self.pool)
            .await
            .expect("retype channel");
        self.f
            .state
            .invalidate_all_accessible_channels_local(self.f.tenant.community());
    }

    async fn drop_database(self) {
        drop(self.f);
        self.pool.close().await;
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        )))
        .execute(&self.admin)
        .await;
    }
}

/// A filter that names a channel of a type added later reads it under the
/// ordinary rules (member, or open), by `#h` on any kinds or by `#d` on
/// group-state kinds, on every read path. No sibling filter in the same
/// request gains it, including a group-state filter that opts in to system
/// channels with `#P` or `#t:["system", <label>]` (NIP-CL).
/// Mutation: load only `system` channels in
/// `get_readable_named_only_channels` → RED (an open channel's non-member,
/// and `#d`, read nothing). Add every named-only channel on opt-in in
/// `filter_channel_scope` → RED (the `#P` and `#t` siblings list it).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn channels_of_a_later_type_are_read_only_by_name() {
    let later = LaterTypeFixture::new().await;
    let f = &later.f;
    let owner = Keys::generate();
    let outsider = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let label = "shared-label";

    let private = create_channel(
        &f.state,
        &f.tenant,
        &owner,
        &[&["visibility", "private"], &["t", label]],
    )
    .await;
    let open = create_channel(&f.state, &f.tenant, &owner, &[&["visibility", "open"]]).await;
    let ordinary = create_channel(&f.state, &f.tenant, &owner, &[&["t", label]]).await;
    let mut message = std::collections::HashMap::new();
    for channel in [private, open, ordinary] {
        let id = publish(f, &owner, 9, "hello", &[&["h", &channel.to_string()]]).await;
        message.insert(channel, id);
    }
    let ordinary_meta = group_state_id(f, ordinary, 39000).await;
    later.retype(private).await;
    later.retype(open).await;

    // A read that names no channel leaves both out.
    assert_eq!(
        req(f, &owner, json!({"kinds": [9]})).await,
        vec![message[&ordinary].clone()],
        "REQ without #h"
    );

    for reader in [&owner, &outsider] {
        let who = if std::ptr::eq(reader, &owner) {
            "member"
        } else {
            "outsider"
        };
        for (channel, readable) in [(private, std::ptr::eq(reader, &owner)), (open, true)] {
            let h = channel.to_string();
            let expected_message = if readable {
                vec![message[&channel].clone()]
            } else {
                Vec::new()
            };
            let expected_count = u64::from(readable);
            let by_h = json!({"kinds": [9], "#h": [h]});
            assert_eq!(
                req(f, reader, by_h.clone()).await,
                expected_message,
                "{who}: REQ #h {channel}"
            );
            assert_eq!(
                count(f, reader, by_h.clone()).await,
                expected_count,
                "{who}: COUNT #h {channel}"
            );
            assert_eq!(
                bridge_ids(bridge(f, reader, "/query", json!([by_h])).await),
                expected_message,
                "{who}: bridge /query #h {channel}"
            );
            assert_eq!(
                bridge_count(bridge(f, reader, "/count", json!([by_h])).await),
                expected_count,
                "{who}: bridge /count #h {channel}"
            );
            let expected_meta = if readable {
                vec![group_state_id(f, channel, 39000).await]
            } else {
                Vec::new()
            };
            let by_d = json!({"kinds": [39000], "#d": [h]});
            assert_eq!(
                req(f, reader, by_d.clone()).await,
                expected_meta,
                "{who}: REQ #d {channel}"
            );
            assert_eq!(
                bridge_ids(bridge(f, reader, "/query", json!([by_d])).await),
                expected_meta,
                "{who}: bridge /query #d {channel}"
            );
        }
    }

    // A sibling that opts in to system channels finds the creator's or the
    // label's ordinary channel, but not the later-type one that the first
    // filter names.
    for sibling in [
        json!({"kinds": [39000], "#P": [owner_hex]}),
        json!({"kinds": [39000], "#t": ["system", label]}),
    ] {
        let filters = json!([{"kinds": [9], "#h": [private.to_string()]}, sibling]);
        let expected = sorted(vec![message[&private].clone(), ordinary_meta.clone()]);
        assert_eq!(
            sorted(req_all(f, &owner, filters.clone()).await),
            expected,
            "REQ with {sibling}"
        );
        assert_eq!(
            count_all(f, &owner, filters.clone()).await,
            2,
            "COUNT with {sibling}"
        );
        assert_eq!(
            sorted(bridge_ids(
                bridge(f, &owner, "/query", filters.clone()).await
            )),
            expected,
            "bridge /query with {sibling}"
        );
        assert_eq!(
            bridge_count(bridge(f, &owner, "/count", filters).await),
            2,
            "bridge /count with {sibling}"
        );
    }

    later.drop_database().await;
}

/// A reader can join a channel of a type added later after the request loads
/// its named-only channels and before it re-checks a named channel. The
/// re-check must keep it in the scope of the filter that names it: a sibling
/// that names no channel reads only the legacy types, and a sibling that opts
/// in to system channels (`#P`) does not gain it either (NIP-CL).
/// Mutation: classify the repaired tail as legacy in
/// `keep_repaired_named_only_channels_named` → RED (the plain sibling gets
/// it); count every repaired named-only channel as system → RED (the `#P`
/// sibling gets it).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_named_channel_of_a_later_type_stays_in_its_named_filter() {
    let later_type = LaterTypeFixture::new().await;
    let (state, tenant) = (&later_type.f.state, &later_type.f.tenant);
    let community = tenant.community();

    let owner = Keys::generate();
    let ordinary = create_channel(state, tenant, &owner, &[]).await;
    let later = create_channel(state, tenant, &owner, &[]).await;
    later_type.retype(later).await;

    let filters: Vec<nostr::Filter> = serde_json::from_value(json!([
        {"kinds": [9], "#h": [later.to_string()]},
        {"kinds": [39000]},
        {"kinds": [39000], "#P": [owner.public_key().to_hex()]},
    ]))
    .expect("filters");
    let mut implicit = state
        .db
        .get_accessible_channel_ids(Scope::User(community, owner.public_key()))
        .await
        .expect("implicit channels");
    assert_eq!(implicit, [ordinary]);
    let mut named_only = crate::handlers::system_channels::NamedOnlyChannels::default();

    crate::api::bridge::repair_requested_channel_access(
        state,
        tenant,
        &filters,
        &owner.public_key().to_bytes(),
        &mut implicit,
        &mut named_only,
    )
    .await
    .expect("repair");

    assert_eq!(implicit, [ordinary], "implicit set stays legacy");
    let scope = |filter| {
        crate::handlers::system_channels::filter_channel_scope(filter, &implicit, &named_only)
            .into_owned()
    };
    assert_eq!(scope(&filters[0]), [ordinary, later], "naming filter");
    assert_eq!(scope(&filters[1]), [ordinary], "sibling filter");
    assert_eq!(scope(&filters[2]), [ordinary], "system opt-in sibling");

    later_type.drop_database().await;
}

/// A request that names channels the cached access set lacks confirms them
/// all in one membership query. Members join the request-local set in request
/// order, each once; a channel the reader is not in stays out.
/// Mutation: push every unconfirmed channel in
/// `confirm_requested_channel_access` → RED (the stranger's channel gets in);
/// skip the push → RED (the reader's channels stay out).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn named_channels_missing_from_the_cache_are_confirmed_together() {
    let f = fixture().await;
    let reader = Keys::generate();
    let stranger = Keys::generate();
    let first = create_channel(&f.state, &f.tenant, &reader, &[]).await;
    let second = create_channel(&f.state, &f.tenant, &reader, &[]).await;
    let foreign = create_channel(&f.state, &f.tenant, &stranger, &[]).await;

    let filters: Vec<nostr::Filter> = serde_json::from_value(json!([
        {"kinds": [9], "#h": [second.to_string(), foreign.to_string()]},
        {"kinds": [9], "#h": [first.to_string(), second.to_string()]},
    ]))
    .expect("filters");
    // The request's cached lookup ran before the reader joined either channel.
    let mut implicit = Vec::new();
    let mut named_only = crate::handlers::system_channels::NamedOnlyChannels::default();

    crate::api::bridge::repair_requested_channel_access(
        &f.state,
        &f.tenant,
        &filters,
        &reader.public_key().to_bytes(),
        &mut implicit,
        &mut named_only,
    )
    .await
    .expect("repair");

    assert_eq!(implicit, [second, first]);
    assert!(named_only.is_empty());
}

/// Every membership notice is a stored kind:44100/44101 tagged with its
/// channel type (`["t","stream"]`, `["t","system"]`). A filter sees a notice
/// only when it knows the type: a filter without `#t` (every client today)
/// sees the legacy types, and a filter with `#t` sees the types it names. One
/// filter can name all types. This holds on every path: live fan-out, REQ
/// history, COUNT, and the HTTP bridge. An untagged notice stored before the
/// tag existed counts as a legacy type.
/// Mutation: drop the type tag in `emit_membership_notification` → RED;
/// drop the `notice_visible` check in `filters_match` → RED (live and
/// post-filtered reads show the system notice); drop the untagged clause in
/// `push_notice_visibility` → RED (the legacy notice disappears).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn membership_notices_reach_only_filters_that_know_their_type() {
    use buzz_core::kind::{KIND_MEMBER_ADDED_NOTIFICATION, KIND_MEMBER_REMOVED_NOTIFICATION};
    let f = fixture().await;
    let owner = Keys::generate();
    let member = Keys::generate();
    let member_hex = member.public_key().to_hex();
    let kinds = [
        KIND_MEMBER_ADDED_NOTIFICATION,
        KIND_MEMBER_REMOVED_NOTIFICATION,
    ];
    let old = json!({"kinds": kinds, "#p": [member_hex]});
    let asks = json!({"kinds": kinds, "#p": [member_hex], "#t": ["system"]});
    let all = json!({
        "kinds": kinds,
        "#p": [member_hex],
        "#t": ["stream", "forum", "dm", "workflow", "system"],
    });

    // The member's live global subscriptions: one as clients send today, one
    // that asks for system notices, and one that names every type. An outsider also holds a subscription
    // that asks. It is registered directly, as if some filter (for example a
    // kindless `ids` lookup) had been admitted, so only the fan-out gate can
    // keep the notices from it.
    let register = |reader: &Keys, subs: &[(&str, &Value)]| {
        let conn_id = Uuid::new_v4();
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        f.state.conn_manager.register(
            conn_id,
            tx,
            tokio::sync::mpsc::channel(4).0,
            tokio::sync::mpsc::channel(1).0,
            None,
            tokio_util::sync::CancellationToken::new(),
            f.tenant.community(),
            Arc::new(std::sync::atomic::AtomicU8::new(0)),
            Arc::new(tokio::sync::Mutex::new(Default::default())),
            3,
            crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        );
        f.state
            .conn_manager
            .set_authenticated_pubkey(conn_id, reader.public_key().to_bytes().to_vec());
        for (sub, filter) in subs {
            f.state.sub_registry.register_scoped(
                f.tenant.community(),
                conn_id,
                (*sub).into(),
                vec![serde_json::from_value((*filter).clone()).expect("filter")],
                None,
            );
        }
        rx
    };
    let mut rx = register(&member, &[("old", &old), ("asks", &asks), ("all", &all)]);
    let outsider = Keys::generate();
    let mut outsider_rx = register(&outsider, &[("outsider", &json!({"#t": ["system"]}))]);

    let system = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    let ordinary = create_channel(&f.state, &f.tenant, &owner, &[]).await;
    for channel in [system, ordinary] {
        publish(
            &f,
            &owner,
            9000,
            "",
            &[&["h", &channel.to_string()], &["p", &member_hex]],
        )
        .await;
    }
    publish(
        &f,
        &owner,
        9001,
        "",
        &[&["h", &system.to_string()], &["p", &member_hex]],
    )
    .await;

    // Notifications are sent after the reply; collect the six frames.
    let mut live = Vec::new();
    let mut ids = std::collections::HashMap::new();
    while live.len() < 6 {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap_or_else(|_| panic!("notices so far: {live:?}"))
            .expect("connection open");
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: Value = serde_json::from_str(&text).expect("relay frame");
        if message[0] != "EVENT" {
            continue;
        }
        let event: nostr::Event = serde_json::from_value(message[2].clone()).expect("event");
        assert_eq!(
            event.pubkey,
            f.state.relay_keypair.public_key(),
            "relay-signed"
        );
        let h = event
            .tags
            .iter()
            .find(|tag| tag.as_slice().first().map(String::as_str) == Some("h"))
            .and_then(|tag| tag.as_slice().get(1).cloned())
            .expect("h tag");
        let channel_type = event
            .tags
            .iter()
            .find(|tag| tag.as_slice().first().map(String::as_str) == Some("t"))
            .and_then(|tag| tag.as_slice().get(1).cloned());
        let expected_type = if h == system.to_string() {
            "system"
        } else {
            "stream"
        };
        assert_eq!(channel_type.as_deref(), Some(expected_type), "type tag");
        let kind = u32::from(event.kind.as_u16());
        ids.insert((kind, h.clone()), event.id.to_hex());
        live.push((message[1].as_str().expect("sub id").to_owned(), kind, h));
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
            .await
            .is_err(),
        "no seventh notice"
    );
    assert_eq!(
        sorted(live),
        sorted(vec![
            (
                "asks".into(),
                KIND_MEMBER_ADDED_NOTIFICATION,
                system.to_string()
            ),
            (
                "asks".into(),
                KIND_MEMBER_REMOVED_NOTIFICATION,
                system.to_string()
            ),
            (
                "old".into(),
                KIND_MEMBER_ADDED_NOTIFICATION,
                ordinary.to_string()
            ),
            (
                "all".into(),
                KIND_MEMBER_ADDED_NOTIFICATION,
                system.to_string()
            ),
            (
                "all".into(),
                KIND_MEMBER_REMOVED_NOTIFICATION,
                system.to_string()
            ),
            (
                "all".into(),
                KIND_MEMBER_ADDED_NOTIFICATION,
                ordinary.to_string()
            ),
        ])
    );
    let ordinary_added = ids[&(KIND_MEMBER_ADDED_NOTIFICATION, ordinary.to_string())].clone();
    let system_notices = sorted(vec![
        ids[&(KIND_MEMBER_ADDED_NOTIFICATION, system.to_string())].clone(),
        ids[&(KIND_MEMBER_REMOVED_NOTIFICATION, system.to_string())].clone(),
    ]);

    // History: the system notices are stored, and only the asking filter
    // reads them.
    assert_eq!(
        req(&f, &member, old.clone()).await,
        std::slice::from_ref(&ordinary_added)
    );
    assert_eq!(count(&f, &member, old.clone()).await, 1);
    assert_eq!(
        bridge_ids(bridge(&f, &member, "/query", json!([old])).await),
        std::slice::from_ref(&ordinary_added)
    );
    assert_eq!(
        bridge_count(bridge(&f, &member, "/count", json!([old])).await),
        1
    );
    assert_eq!(sorted(req(&f, &member, asks.clone()).await), system_notices);
    assert_eq!(count(&f, &member, asks.clone()).await, 2);
    assert_eq!(
        sorted(bridge_ids(
            bridge(&f, &member, "/query", json!([asks])).await
        )),
        system_notices
    );
    // Replay with `since` works for the asking filter.
    let mut since = asks.clone();
    since["since"] = json!(0);
    assert_eq!(sorted(req(&f, &member, since).await), system_notices);
    // One filter that names every type reads all three notices.
    let every_notice = {
        let mut ids = system_notices.clone();
        ids.push(ordinary_added.clone());
        sorted(ids)
    };
    assert_eq!(sorted(req(&f, &member, all.clone()).await), every_notice);
    assert_eq!(count(&f, &member, all.clone()).await, 3);
    assert_eq!(
        sorted(bridge_ids(
            bridge(&f, &member, "/query", json!([all])).await
        )),
        every_notice
    );

    // A notice stored before notices had a type tag counts as a legacy type:
    // filters without `#t`, and filters that name a legacy type, read it.
    let legacy_channel = Uuid::new_v4().to_string();
    let legacy = nostr::EventBuilder::new(
        nostr::Kind::Custom(KIND_MEMBER_ADDED_NOTIFICATION as u16),
        "",
    )
    .tags([
        nostr::Tag::parse(["p", &member_hex]).unwrap(),
        nostr::Tag::parse(["h", &legacy_channel]).unwrap(),
    ])
    .sign_with_keys(&f.state.relay_keypair)
    .expect("sign");
    f.state
        .db
        .insert_event(Scope::Home(f.tenant.community()), &legacy)
        .await
        .expect("store legacy notice");
    let legacy_id = legacy.id.to_hex();
    let with_legacy = |ids: &[String]| {
        let mut ids = ids.to_vec();
        ids.push(legacy_id.clone());
        sorted(ids)
    };
    assert_eq!(
        sorted(req(&f, &member, old.clone()).await),
        with_legacy(std::slice::from_ref(&ordinary_added))
    );
    assert_eq!(count(&f, &member, old.clone()).await, 2);
    assert_eq!(
        sorted(req(&f, &member, all.clone()).await),
        with_legacy(&every_notice)
    );
    assert_eq!(count(&f, &member, all.clone()).await, 4);
    assert_eq!(sorted(req(&f, &member, asks.clone()).await), system_notices);

    // Knowing a notice's id is not authorization: only its target reads,
    // counts or receives it, with or without `kinds`.
    // Mutation: drop 44100/44101 from RESULT_GATED_KINDS → RED.
    assert!(
        outsider_rx.try_recv().is_err(),
        "live fan-out reached a non-target"
    );
    let by_id = |with_kinds: bool| {
        let mut filter = json!({"ids": system_notices, "#t": ["system"]});
        if with_kinds {
            filter["kinds"] = json!(kinds);
        }
        filter
    };
    for with_kinds in [true, false] {
        let filter = by_id(with_kinds);
        assert!(
            req(&f, &outsider, filter.clone()).await.is_empty(),
            "{filter}"
        );
        assert_eq!(count(&f, &outsider, filter.clone()).await, 0, "{filter}");
        assert!(
            bridge_ids(bridge(&f, &outsider, "/query", json!([filter])).await).is_empty(),
            "{filter}"
        );
        assert_eq!(
            bridge_count(bridge(&f, &outsider, "/count", json!([filter])).await),
            0,
            "{filter}"
        );
    }
    // The target's own kindless id lookup still works.
    assert_eq!(sorted(req(&f, &member, by_id(false)).await), system_notices);
}

/// The database returns only legacy-type notices unless the query names
/// other types, so a read path that builds its own `EventQuery` and forgets
/// the rule still hides system notices.
/// Mutation: drop `push_notice_visibility` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn the_database_returns_only_legacy_type_notices_by_default() {
    use buzz_core::kind::KIND_MEMBER_ADDED_NOTIFICATION;
    let f = fixture().await;
    let owner = Keys::generate();
    let member = Keys::generate();
    let member_hex = member.public_key().to_hex();
    let system = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    let ordinary = create_channel(&f.state, &f.tenant, &owner, &[]).await;
    for channel in [system, ordinary] {
        publish(
            &f,
            &owner,
            9000,
            "",
            &[&["h", &channel.to_string()], &["p", &member_hex]],
        )
        .await;
    }
    // Kindless, but global only: the notices are the only global events
    // that mention the member.
    let base = EventQuery {
        p_tag_hex: Some(member_hex.clone()),
        global_only: true,
        ..EventQuery::for_community(f.tenant.community())
    };
    let channels_of = |events: Vec<buzz_core::StoredEvent>| {
        sorted(
            events
                .into_iter()
                .map(|stored| {
                    stored
                        .event
                        .tags
                        .iter()
                        .find(|tag| tag.as_slice().first().map(String::as_str) == Some("h"))
                        .and_then(|tag| tag.as_slice().get(1).cloned())
                        .expect("h tag")
                })
                .collect(),
        )
    };
    // Notifications are written after the reply; wait for both.
    let mut all = Vec::new();
    for _ in 0..50 {
        all = channels_of(
            f.state
                .db
                .query_events(
                    Scope::Home(base.community_id),
                    &EventQuery {
                        notice_channel_types: Some(vec!["stream".into(), "system".into()]),
                        ..base.clone()
                    },
                )
                .await
                .expect("query"),
        );
        if all.len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(all, sorted(vec![system.to_string(), ordinary.to_string()]));

    for query in [
        base.clone(),
        EventQuery {
            kinds: Some(vec![KIND_MEMBER_ADDED_NOTIFICATION as i32]),
            ..base.clone()
        },
    ] {
        assert_eq!(
            channels_of(
                f.state
                    .db
                    .query_events(query.scope(), &query)
                    .await
                    .expect("query")
            ),
            [ordinary.to_string()]
        );
        assert_eq!(
            f.state
                .db
                .count_events(query.scope(), &query)
                .await
                .expect("count"),
            1
        );
    }
    let only_system = EventQuery {
        notice_channel_types: Some(vec!["system".into()]),
        ..base.clone()
    };
    assert_eq!(
        channels_of(
            f.state
                .db
                .query_events(only_system.scope(), &only_system)
                .await
                .expect("query")
        ),
        [system.to_string()]
    );
    assert_eq!(
        f.state
            .db
            .count_events(only_system.scope(), &only_system)
            .await
            .expect("count"),
        1
    );
}

/// A group-state filter with `#t:["system"]` or any `#P` finds the system
/// channels the reader can read, and still matches as usual: a creator plus
/// a label finds that creator's one labeled channel.
/// Mutation: make `filter_opts_in` return false → RED (discovery finds
/// nothing). Drop the readability check from the opt-in → RED (an outsider
/// finds the private channel).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn system_channels_are_found_by_type_or_creator() {
    let f = fixture().await;
    let owner = Keys::generate();
    let outsider = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let label = "agent-attention";

    let private = create_channel(
        &f.state,
        &f.tenant,
        &owner,
        &[&["channel_type", "system"], &["t", label]],
    )
    .await;
    let open = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &owner,
        open,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the system channel");
    let ordinary = create_channel(&f.state, &f.tenant, &owner, &[]).await;
    // Another creator's channel with the same label: #P must exclude it.
    let lookalike = create_channel(&f.state, &f.tenant, &outsider, &[&["t", label]]).await;

    let meta = |channel| group_state_id(&f, channel, 39000);
    let (private_meta, open_meta, ordinary_meta, lookalike_meta) = (
        meta(private).await,
        meta(open).await,
        meta(ordinary).await,
        meta(lookalike).await,
    );

    // #t:["system"]: members find both; outsiders find only the open one.
    assert_eq!(
        sorted(req(&f, &owner, json!({"kinds": [39000], "#t": ["system"]})).await),
        sorted(vec![private_meta.clone(), open_meta.clone()]),
        "member #t:system"
    );
    assert_eq!(
        req(&f, &outsider, json!({"kinds": [39000], "#t": ["system"]})).await,
        vec![open_meta.clone()],
        "outsider #t:system"
    );
    // A member lists its own system channels from kind:39002.
    assert_eq!(
        sorted(
            req(
                &f,
                &owner,
                json!({"kinds": [39002], "#p": [owner_hex], "#t": ["system"]})
            )
            .await
        ),
        sorted(vec![
            group_state_id(&f, private, 39002).await,
            group_state_id(&f, open, 39002).await,
        ]),
        "member 39002 #p:[me] #t:system"
    );
    // #P opts in, so a creator's channels include its system channels.
    assert_eq!(
        sorted(req(&f, &owner, json!({"kinds": [39000], "#P": [owner_hex]})).await),
        sorted(vec![private_meta.clone(), open_meta.clone(), ordinary_meta]),
        "member #P"
    );
    // Creator plus label finds exactly the one channel, in SQL.
    let lookup = json!({"kinds": [39000], "#P": [owner_hex], "#t": [label], "limit": 1});
    assert_eq!(
        req(&f, &owner, lookup.clone()).await,
        vec![private_meta.clone()],
        "creator + label"
    );
    assert!(
        req(&f, &outsider, lookup.clone()).await.is_empty(),
        "an outsider cannot find a private system channel"
    );
    // A label alone is not an opt-in.
    assert_eq!(
        req(&f, &owner, json!({"kinds": [39000], "#t": [label]})).await,
        vec![lookalike_meta],
        "label alone"
    );
    // The same opt-in on COUNT and the HTTP bridge.
    assert_eq!(
        count(&f, &owner, json!({"kinds": [39000], "#t": ["system"]})).await,
        2,
        "COUNT #t:system"
    );
    assert_eq!(
        bridge_ids(bridge(&f, &owner, "/query", json!([lookup])).await),
        vec![private_meta],
        "bridge creator + label"
    );
    assert_eq!(
        bridge_count(
            bridge(
                &f,
                &outsider,
                "/count",
                json!([{"kinds": [39000], "#t": ["system"]}])
            )
            .await
        ),
        1,
        "bridge /count outsider #t:system"
    );
}

/// An unlisted open system channel is read only by naming it, for a
/// non-member: `#t:["system"]` and `#P` discovery leave it out, also when a
/// sibling filter in the same request names it, and naming it by `#h` or
/// `#d` reads it. Its members still find it by the opt-in (NIP-CL).
/// Mutation: make `opt_in` always true in `get_readable_named_only_channels`,
/// or ignore it in `NamedOnlyChannels::from_readable` → RED (the sibling of a
/// filter that names it finds it). The branch that loads it only when named
/// is covered in buzz-db (`an_unlisted_system_channel_is_read_only_by_name`).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn unlisted_system_channels_are_found_only_by_name() {
    let f = fixture().await;
    let owner = Keys::generate();
    let outsider = Keys::generate();
    let owner_hex = owner.public_key().to_hex();

    let listed = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    let unlisted =
        create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &owner,
        listed,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the listed system channel");
    edit_channel(
        &f.state,
        &f.tenant,
        &owner,
        unlisted,
        &[&["visibility", "open"], &["unlisted", "true"]],
    )
    .await
    .expect("open the system channel unlisted");
    let h = unlisted.to_string();
    let message = publish(&f, &owner, 9, "hello", &[&["h", &h]]).await;
    let listed_meta = group_state_id(&f, listed, 39000).await;
    let unlisted_meta = group_state_id(&f, unlisted, 39000).await;

    // Opt-in discovery: members find both, outsiders only the listed one.
    for opt_in in [
        json!({"kinds": [39000], "#t": ["system"]}),
        json!({"kinds": [39000], "#P": [owner_hex]}),
    ] {
        assert_eq!(
            sorted(req(&f, &owner, opt_in.clone()).await),
            sorted(vec![listed_meta.clone(), unlisted_meta.clone()]),
            "member {opt_in}"
        );
        assert_eq!(
            req(&f, &outsider, opt_in.clone()).await,
            vec![listed_meta.clone()],
            "outsider {opt_in}"
        );
        assert_eq!(
            count(&f, &outsider, opt_in.clone()).await,
            1,
            "outsider COUNT {opt_in}"
        );
        assert_eq!(
            bridge_ids(bridge(&f, &outsider, "/query", json!([opt_in])).await),
            vec![listed_meta.clone()],
            "outsider bridge /query {opt_in}"
        );
    }

    // Naming it reads it.
    assert_eq!(
        req(&f, &outsider, json!({"kinds": [9], "#h": [h]})).await,
        vec![message.clone()],
        "outsider #h"
    );
    assert_eq!(
        req(&f, &outsider, json!({"kinds": [39000], "#d": [h]})).await,
        vec![unlisted_meta.clone()],
        "outsider #d"
    );

    // A sibling that opts in does not gain the channel the first filter names.
    let filters = json!([
        {"kinds": [9], "#h": [h]},
        {"kinds": [39000], "#t": ["system"]},
    ]);
    let expected = sorted(vec![message, listed_meta]);
    assert_eq!(
        sorted(req_all(&f, &outsider, filters.clone()).await),
        expected,
        "outsider REQ with a naming sibling"
    );
    assert_eq!(
        count_all(&f, &outsider, filters.clone()).await,
        2,
        "outsider COUNT with a naming sibling"
    );
    assert_eq!(
        sorted(bridge_ids(bridge(&f, &outsider, "/query", filters).await)),
        expected,
        "outsider bridge /query with a naming sibling"
    );
}

/// GET a workflow's runs as `reader`, returning the response status.
async fn workflow_runs_status(f: &Fixture, reader: &Keys, workflow: Uuid) -> u16 {
    use axum::body::Body;
    use axum::http::{header, Request};
    use tower::ServiceExt;

    crate::router::build_router(f.state.clone())
        .oneshot(
            Request::get(format!("/workflows/{workflow}/runs"))
                .header(header::HOST, &f.host)
                .header("x-pubkey", reader.public_key().to_hex())
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router")
        .status()
        .as_u16()
}

/// A workflow names its channel, so the workflows API reads a workflow in a
/// system channel under the ordinary rules: members read it, outsiders read
/// it only when the channel is open, and a private one answers 404 like a
/// missing workflow.
/// Mutation: drop the `get_readable_named_only_channels` check from
/// `authorize_workflow_read` → RED (members get 404 for their own system
/// channel's workflow).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn workflows_in_system_channels_follow_channel_access() {
    let f = fixture().await;
    let owner = Keys::generate();
    let outsider = Keys::generate();

    let private = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    let open = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &owner,
        open,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the system channel");
    let ordinary = create_channel(&f.state, &f.tenant, &owner, &[&["visibility", "private"]]).await;

    let owner_bytes = owner.public_key().to_bytes();
    f.state
        .db
        .ensure_user(Scope::Home(f.tenant.community()), &owner_bytes)
        .await
        .expect("workflow owner user");
    let workflow = |channel: Uuid| {
        let state = f.state.clone();
        let community = f.tenant.community();
        async move {
            state
                .db
                .create_workflow(
                    Scope::Channel(community, channel),
                    &owner_bytes,
                    &format!("wf-{}", channel.simple()),
                    "{}",
                    &[0; 32],
                )
                .await
                .expect("create workflow")
        }
    };
    let (private_wf, open_wf, ordinary_wf) = (
        workflow(private).await,
        workflow(open).await,
        workflow(ordinary).await,
    );

    let cases = [
        (&owner, private_wf, 200, "member, private system channel"),
        (&owner, open_wf, 200, "member, open system channel"),
        (&owner, ordinary_wf, 200, "member, ordinary channel"),
        (
            &outsider,
            private_wf,
            404,
            "outsider, private system channel",
        ),
        (&outsider, open_wf, 200, "outsider, open system channel"),
        (
            &outsider,
            ordinary_wf,
            404,
            "outsider, private ordinary channel",
        ),
    ];
    for (reader, workflow, expected, case) in cases {
        assert_eq!(
            workflow_runs_status(&f, reader, workflow).await,
            expected,
            "{case}"
        );
    }
}

/// A live REQ through the production handler, on a connection that fan-out
/// can reach. `history` holds the event IDs sent before EOSE.
pub(super) struct LiveReq {
    conn: Arc<crate::connection::ConnectionState>,
    rx: tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
    pub(super) history: Vec<String>,
}

impl LiveReq {
    pub(super) async fn open(f: &Fixture, reader: &Keys, filters: Value) -> Self {
        let (conn, rx) = test_conn(&f.tenant, reader);
        f.state.conn_manager.register(
            conn.conn_id,
            conn.send_tx.clone(),
            conn.ctrl_tx.clone(),
            conn.terminal_ctrl_tx.clone(),
            None,
            conn.cancel.clone(),
            f.tenant.community(),
            conn.backpressure_count.clone(),
            conn.subscriptions.clone(),
            conn.grace_limit,
            crate::state::CommunityConnectionControl::new(conn.cancel.clone()),
        );
        f.state
            .conn_manager
            .set_authenticated_pubkey(conn.conn_id, reader.public_key().to_bytes().to_vec());
        let mut live = Self {
            conn,
            rx,
            history: Vec::new(),
        };
        live.req(f, filters).await;
        live
    }

    /// Send a REQ for sub `s` (replacing any earlier one) and drain to EOSE.
    async fn req(&mut self, f: &Fixture, filters: Value) {
        let filters: Vec<nostr::Filter> = serde_json::from_value(filters).expect("filters");
        let before = vec![None; filters.len()];
        crate::handlers::req::handle_req(
            "s".into(),
            filters,
            before,
            self.conn.clone(),
            f.state.clone(),
        )
        .await;
        self.history.clear();
        loop {
            let (kind, frame) = self
                .frame(std::time::Duration::from_secs(5))
                .await
                .expect("EOSE");
            match kind.as_str() {
                "EVENT" => self
                    .history
                    .push(frame[2]["id"].as_str().expect("id").to_owned()),
                "EOSE" => return,
                other => panic!("unexpected frame {other}: {frame}"),
            }
        }
    }

    async fn frame(&mut self, wait: std::time::Duration) -> Option<(String, Value)> {
        loop {
            let frame = tokio::time::timeout(wait, self.rx.recv()).await.ok()??;
            let axum::extract::ws::Message::Text(text) = frame else {
                continue;
            };
            let message: Value = serde_json::from_str(&text).expect("relay frame");
            return Some((message[0].as_str().expect("frame type").to_owned(), message));
        }
    }

    /// The next live event, as `(kind, d or h tag, id)`.
    pub(super) async fn next_event(&mut self) -> (u16, String, String) {
        let (kind, frame) = self
            .frame(std::time::Duration::from_secs(5))
            .await
            .expect("live event");
        assert_eq!(kind, "EVENT", "{frame}");
        let event: nostr::Event = serde_json::from_value(frame[2].clone()).expect("event");
        let scope = event
            .tags
            .iter()
            .find(|tag| matches!(tag.as_slice().first().map(String::as_str), Some("d" | "h")))
            .and_then(|tag| tag.as_slice().get(1).cloned())
            .unwrap_or_default();
        (event.kind.as_u16(), scope, event.id.to_hex())
    }

    pub(super) async fn assert_quiet(&mut self, who: &str) {
        if let Some(frame) = self.frame(std::time::Duration::from_millis(200)).await {
            panic!("{who}: unexpected frame {frame:?}");
        }
    }

    async fn close(&self, f: &Fixture) {
        crate::handlers::close::handle_close("s".into(), self.conn.clone(), f.state.clone()).await;
    }
}

async fn refcount(f: &Fixture, topic: buzz_pubsub::EventTopic) -> usize {
    f.state.pubsub.topic_refcount(&f.tenant, topic).await
}

/// Hand a relay-signed kind:39000 for `channel` to the handler that receives
/// another pod's events from Redis. This covers the receive side only, not
/// publishing or Redis transport.
async fn fan_out_from_another_pod(f: &Fixture, channel: Uuid, name: &str) -> String {
    let event = EventBuilder::new(Kind::Custom(39000), "")
        .tags([
            Tag::parse(["d", &channel.to_string()]).unwrap(),
            Tag::parse(["name", name]).unwrap(),
        ])
        .sign_with_keys(&f.state.relay_keypair)
        .expect("sign 39000");
    let id = event.id.to_hex();
    crate::handlers::event::fan_out_pubsub_event(
        &f.state,
        buzz_pubsub::ChannelEvent {
            community_id: f.tenant.community(),
            topic: buzz_pubsub::EventTopic::Channel(channel),
            channel_id: Some(channel),
            event,
        },
    )
    .await;
    id
}

/// A `#d` group-state REQ keeps receiving its channel's replacements after
/// EOSE, from this pod and through the handler for other pods' events, for
/// every reader who may read the
/// channel: a private channel's member and an open channel's outsider. A
/// private channel's outsider gets neither history nor live updates, and
/// never retains the channel's topic. CLOSE and same-ID replacement release
/// each retained topic once.
/// Mutation: give a filter without `#h` only the global scope in
/// `filter_live_scope` → RED (no live replacement after EOSE).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn group_state_replacements_reach_live_d_subscribers() {
    use buzz_pubsub::EventTopic;
    let f = fixture().await;
    let owner = Keys::generate();
    let outsider = Keys::generate();
    let private = create_channel(&f.state, &f.tenant, &owner, &[&["visibility", "private"]]).await;
    let open = create_channel(&f.state, &f.tenant, &owner, &[&["visibility", "open"]]).await;
    let by_d = |channel: Uuid| json!([{"kinds": [39000], "#d": [channel.to_string()]}]);

    let mut member = LiveReq::open(&f, &owner, by_d(private)).await;
    let mut open_outsider = LiveReq::open(&f, &outsider, by_d(open)).await;
    let mut private_outsider = LiveReq::open(&f, &outsider, by_d(private)).await;
    assert_eq!(member.history, [group_state_id(&f, private, 39000).await]);
    assert_eq!(
        open_outsider.history,
        [group_state_id(&f, open, 39000).await]
    );
    assert!(private_outsider.history.is_empty());
    assert_eq!(refcount(&f, EventTopic::Channel(private)).await, 1);
    assert_eq!(refcount(&f, EventTopic::Channel(open)).await, 1);
    assert_eq!(refcount(&f, EventTopic::Global).await, 3);

    // This pod: the relay publishes a replacement after each edit.
    for channel in [private, open] {
        edit_channel(
            &f.state,
            &f.tenant,
            &owner,
            channel,
            &[&["name", "renamed"]],
        )
        .await
        .expect("edit");
    }
    assert_eq!(
        member.next_event().await,
        (
            39000,
            private.to_string(),
            group_state_id(&f, private, 39000).await
        )
    );
    assert_eq!(
        open_outsider.next_event().await,
        (
            39000,
            open.to_string(),
            group_state_id(&f, open, 39000).await
        )
    );

    // Another pod's event, at the Redis receive handler.
    let private_id = fan_out_from_another_pod(&f, private, "from-redis").await;
    let open_id = fan_out_from_another_pod(&f, open, "from-redis").await;
    assert_eq!(
        member.next_event().await,
        (39000, private.to_string(), private_id)
    );
    assert_eq!(
        open_outsider.next_event().await,
        (39000, open.to_string(), open_id)
    );
    private_outsider.assert_quiet("private outsider").await;
    member.assert_quiet("member").await;
    open_outsider.assert_quiet("open outsider").await;

    // Same-ID replacement moves the member's channel topic, once.
    member.req(&f, by_d(open)).await;
    assert_eq!(refcount(&f, EventTopic::Channel(private)).await, 0);
    assert_eq!(refcount(&f, EventTopic::Channel(open)).await, 2);
    assert_eq!(refcount(&f, EventTopic::Global).await, 3);

    for live in [&member, &open_outsider, &private_outsider] {
        live.close(&f).await;
    }
    assert_eq!(refcount(&f, EventTopic::Channel(open)).await, 0);
    assert_eq!(refcount(&f, EventTopic::Global).await, 0);
}

/// In a REQ that mixes named and unnamed filters, the named filters keep
/// live delivery for their own channel and the unnamed filter keeps global
/// events. A `#P` or `#t:["system", <label>]` sibling of a filter that names
/// a channel of a later type never receives that channel's replacements.
/// Mutation: register every filter under the request's named channels →
/// RED (the siblings receive the later-type channel's kind:39000).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn named_filters_keep_live_delivery_beside_unnamed_siblings() {
    use buzz_pubsub::EventTopic;
    let later = LaterTypeFixture::new().await;
    let f = &later.f;
    let owner = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let label = "shared-label";
    let future = create_channel(&f.state, &f.tenant, &owner, &[&["t", label]]).await;
    later.retype(future).await;
    let h = future.to_string();

    let mut mixed = LiveReq::open(
        f,
        &owner,
        json!([
            {"kinds": [39000], "#d": [h]},
            {"kinds": [9], "#h": [h]},
            {"kinds": [1], "authors": [owner_hex]},
        ]),
    )
    .await;
    assert_eq!(mixed.history, [group_state_id(f, future, 39000).await]);
    let mut siblings = Vec::new();
    for sibling in [
        json!({"kinds": [39000], "#P": [owner_hex]}),
        json!({"kinds": [39000], "#t": ["system", label]}),
    ] {
        let live = LiveReq::open(f, &owner, json!([{"kinds": [9], "#h": [h]}, sibling])).await;
        assert!(live.history.is_empty(), "{sibling}: {:?}", live.history);
        siblings.push((sibling, live));
    }
    assert_eq!(refcount(f, EventTopic::Channel(future)).await, 3);
    assert_eq!(refcount(f, EventTopic::Global).await, 3);

    let message = publish(f, &owner, 9, "hello", &[&["h", &h]]).await;
    let note = publish(f, &owner, 1, "global", &[]).await;
    edit_channel(&f.state, &f.tenant, &owner, future, &[&["name", "renamed"]])
        .await
        .expect("edit");
    let replacement = group_state_id(f, future, 39000).await;

    let mut received = Vec::new();
    for _ in 0..3 {
        received.push(mixed.next_event().await);
    }
    assert_eq!(
        sorted(received),
        sorted(vec![
            (9, h.clone(), message.clone()),
            (1, String::new(), note),
            (39000, h.clone(), replacement),
        ])
    );
    mixed.assert_quiet("mixed").await;
    for (sibling, live) in &mut siblings {
        assert_eq!(live.next_event().await, (9, h.clone(), message.clone()));
        live.assert_quiet(&sibling.to_string()).await;
    }

    mixed.close(f).await;
    for (_, live) in &siblings {
        live.close(f).await;
    }
    assert_eq!(refcount(f, EventTopic::Channel(future)).await, 0);
    assert_eq!(refcount(f, EventTopic::Global).await, 0);
    later.drop_database().await;
}

/// A group-state `#d` REQ that names more channels than the explicit-channel
/// limit is served, not refused, as it was before `#d` routed live: its
/// history comes from the cached access set, and it routes community-global
/// only, retaining no per-channel topic. Clients such as the legacy desktop
/// app send one unbatched `#d` query for every channel the user is in.
/// Mutation: refuse when `channels_named_by_filters` exceeds the limit → RED
/// (CLOSED instead of EOSE).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn group_state_names_past_the_channel_limit_are_served() {
    use buzz_pubsub::EventTopic;
    let f = fixture().await;
    let reader = Keys::generate();
    let channel = create_channel(&f.state, &f.tenant, &reader, &[&["visibility", "private"]]).await;
    let mut d = vec![channel.to_string()];
    d.extend(
        (0..crate::handlers::req::MAX_EXPLICIT_CHANNEL_VALUES).map(|_| Uuid::new_v4().to_string()),
    );

    let live = LiveReq::open(&f, &reader, json!([{"kinds": [39000], "#d": d}])).await;
    assert_eq!(live.history, [group_state_id(&f, channel, 39000).await]);
    assert_eq!(refcount(&f, EventTopic::Channel(channel)).await, 0);
    assert_eq!(refcount(&f, EventTopic::Global).await, 1);

    live.close(&f).await;
    assert_eq!(refcount(&f, EventTopic::Global).await, 0);
}

/// A cache-negative on a non-writer pod can lag a join. A REQ confirms every
/// channel its filters name against the database, so a recently joined
/// channel still enters the history and live scope of the filter that names
/// it, in both shapes that name a channel without every filter using `#h`:
/// a group-state `#d` filter, and an `#h` filter beside a channel-less one.
/// Mutation: confirm only `extract_channel_ids_from_filters_limited`'s
/// all-`#h` set in `handle_req` → RED (no history, no channel topic, no live
/// event).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn named_channels_missing_from_a_stale_cache_still_route_live() {
    use buzz_pubsub::EventTopic;
    let f = fixture().await;
    let reader = Keys::generate();
    let channel = create_channel(&f.state, &f.tenant, &reader, &[&["visibility", "private"]]).await;
    let h = channel.to_string();
    let reader_hex = reader.public_key().to_hex();
    // This pod cached the reader's access set before the join.
    let stale = || {
        f.state.seed_member_channels(
            (
                f.tenant.community(),
                reader.public_key().to_bytes().to_vec(),
            ),
            Default::default(),
        );
    };

    stale();
    let mut by_d = LiveReq::open(&f, &reader, json!([{"kinds": [39000], "#d": [h]}])).await;
    assert_eq!(by_d.history, [group_state_id(&f, channel, 39000).await]);
    stale();
    let mut mixed = LiveReq::open(
        &f,
        &reader,
        json!([
            {"kinds": [9], "#h": [h]},
            {"kinds": [1], "authors": [reader_hex]},
        ]),
    )
    .await;
    assert_eq!(refcount(&f, EventTopic::Channel(channel)).await, 2);

    let message = publish(&f, &reader, 9, "hello", &[&["h", &h]]).await;
    assert_eq!(mixed.next_event().await, (9, h.clone(), message));
    edit_channel(
        &f.state,
        &f.tenant,
        &reader,
        channel,
        &[&["name", "renamed"]],
    )
    .await
    .expect("edit");
    assert_eq!(
        by_d.next_event().await,
        (39000, h.clone(), group_state_id(&f, channel, 39000).await)
    );
    by_d.assert_quiet("by #d").await;
    mixed.assert_quiet("mixed").await;

    by_d.close(&f).await;
    mixed.close(&f).await;
    assert_eq!(refcount(&f, EventTopic::Channel(channel)).await, 0);
}

/// A token scoped to one of two readable system channels reads only that one
/// through WebSocket REQ and COUNT, whether the request's named-only access
/// comes from the access caches (discovery alone) or from the database (a
/// sibling filter names a channel outside the cached sets).
/// Mutation: pass `None` instead of the token scope to
/// `readable_named_only_channels_for_filters` in `req.rs` or `count.rs` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_token_scope_narrows_system_channels_on_both_access_paths() {
    let f = fixture().await;
    let owner = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let allowed = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    let other = create_channel(&f.state, &f.tenant, &owner, &[&["channel_type", "system"]]).await;
    // A stranger's unlisted open channel: readable by name, but in neither
    // cached set for the owner, so naming it takes the database path.
    let stranger = Keys::generate();
    let unlisted = create_channel(&f.state, &f.tenant, &stranger, &[]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &stranger,
        unlisted,
        &[&["visibility", "open"], &["unlisted", "true"]],
    )
    .await
    .expect("open the channel unlisted");
    let discovery = json!({"kinds": [39002], "#p": [owner_hex], "#t": ["system"]});
    let by_name = json!({"kinds": [9], "#h": [unlisted.to_string()]});

    // Unscoped, discovery finds both, so the scoped results below are the
    // token's doing.
    assert_eq!(
        sorted(req(&f, &owner, discovery.clone()).await),
        sorted(vec![
            group_state_id(&f, allowed, 39002).await,
            group_state_id(&f, other, 39002).await,
        ]),
        "unscoped discovery"
    );
    let token = || Some(vec![allowed, unlisted]);
    let roster = vec![group_state_id(&f, allowed, 39002).await];
    for (path, filters) in [
        ("cache", json!([discovery.clone()])),
        ("database", json!([discovery.clone(), by_name.clone()])),
    ] {
        assert_eq!(
            req_all_scoped(&f, &owner, filters.clone(), token()).await,
            roster,
            "REQ via {path}"
        );
        assert_eq!(
            count_all_scoped(&f, &owner, filters, token()).await,
            1,
            "COUNT via {path}"
        );
    }
}

/// A strong `POST /query` sees a system channel its caller just created even
/// when this pod's cached member set predates the create (a peer pod that has
/// not yet seen the membership invalidation). This is buzz-app's
/// create-then-look-up-by-label sequence.
/// Mutation: skip `refresh_member_channels` for strong reads in
/// `query_member_events` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_strong_query_sees_a_just_created_system_channel_past_a_stale_cache() {
    let f = fixture().await;
    let owner = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let label = "agent-config";
    let channel = create_channel(
        &f.state,
        &f.tenant,
        &owner,
        &[&["channel_type", "system"], &["t", label]],
    )
    .await;
    let stale = || {
        f.state.seed_member_channels(
            (f.tenant.community(), owner.public_key().to_bytes().to_vec()),
            Default::default(),
        );
    };
    let lookup = json!({"kinds": [39000], "#P": [owner_hex], "#t": [label]});
    let mut strong = lookup.clone();
    strong["consistency"] = json!("strong");

    // The stale entry is in effect: a default read answers from it.
    stale();
    assert_eq!(
        bridge_ids(bridge(&f, &owner, "/query", json!([lookup])).await),
        Vec::<String>::new(),
        "default read answers from the stale cache"
    );
    stale();
    assert_eq!(
        bridge_ids(bridge(&f, &owner, "/query", json!([strong])).await),
        [group_state_id(&f, channel, 39000).await],
        "strong read refreshes the member half"
    );
}

/// A strong `POST /query` that needs named-only channels drops a membership
/// this pod still caches (a peer pod's removal whose invalidation never
/// arrived), and caches the fresh member half. A strong read that needs no
/// named-only channel reads no member half and leaves the cache alone.
/// Mutation: skip `refresh_member_channels` for strong reads, or call it for
/// every strong read, in `query_member_events` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_strong_query_drops_a_stale_cached_membership() {
    let f = fixture().await;
    let owner = Keys::generate();
    let outsider = Keys::generate();
    let label = "agent-config";
    let channel = create_channel(
        &f.state,
        &f.tenant,
        &owner,
        &[&["channel_type", "system"], &["t", label]],
    )
    .await;
    let key = (
        f.tenant.community(),
        outsider.public_key().to_bytes().to_vec(),
    );
    let stale = || {
        f.state.seed_member_channels(
            key.clone(),
            buzz_db::channel_members::ChannelSet {
                implicit: Vec::new(),
                named_only: vec![(channel, "system".to_owned())],
            },
        );
    };
    let cached = || {
        f.state
            .member_channels_cache
            .get(&key)
            .map(|member| member.set.named_only.clone())
    };
    let owner_hex = owner.public_key().to_hex();
    let lookup = json!({"kinds": [39000], "#P": [owner_hex], "#t": [label]});
    let mut strong_lookup = lookup.clone();
    strong_lookup["consistency"] = json!("strong");
    let meta = group_state_id(&f, channel, 39000).await;

    // The stale entry is in effect: a default read answers from it.
    stale();
    assert_eq!(
        bridge_ids(bridge(&f, &outsider, "/query", json!([lookup.clone()])).await),
        [meta],
        "default read answers from the stale cache"
    );

    // A strong read that needs no named-only channel keeps the entry.
    let plain = json!({"kinds": [9], "consistency": "strong"});
    bridge(&f, &outsider, "/query", json!([plain])).await;
    assert_eq!(
        cached(),
        Some(vec![(channel, "system".to_owned())]),
        "a strong read without named-only needs reads no member half"
    );

    // A strong opt-in read refreshes the member half: the channel is gone
    // from its answer and from the cache.
    assert_eq!(
        bridge_ids(bridge(&f, &outsider, "/query", json!([strong_lookup])).await),
        Vec::<String>::new(),
        "strong read drops the stale membership"
    );
    assert_eq!(
        cached(),
        Some(Vec::new()),
        "the fresh member half is cached"
    );
    assert_eq!(
        bridge_ids(bridge(&f, &outsider, "/query", json!([lookup])).await),
        Vec::<String>::new(),
        "later default reads use the fresh entry"
    );
}

/// A strong read's member refresh reuses a member half its own request just
/// read (a cache miss) and re-reads one taken from the cache. A membership
/// written between the lookup and the refresh tells them apart: only a second
/// read sees it. So a cold reconnect does one member read, not two.
/// Mutation: set `member_read` to false in `get_channel_access_cached`, or
/// never skip in `refresh_member_channels` → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_strong_refresh_reads_the_member_half_only_after_a_cache_hit() {
    let f = fixture().await;
    let owner = Keys::generate();
    let reader = Keys::generate();
    let community = f.tenant.community();
    let pubkey = reader.public_key().to_bytes().to_vec();
    let named =
        |access: &crate::state::ChannelAccess| access.named_only().cloned().collect::<Vec<_>>();
    let channel = create_channel(
        &f.state,
        &f.tenant,
        &owner,
        &[&["channel_type", "system"], &["t", "agent-config"]],
    )
    .await;

    // Cold: the lookup reads the member half, so the refresh does not.
    let mut cold = f
        .state
        .get_channel_access_cached(community, &pubkey)
        .await
        .expect("cold lookup");
    // Straight to the database: no invalidation reaches the cache.
    f.state
        .db
        .add_member(
            Scope::Channel(community, channel),
            &pubkey,
            buzz_core::channel::MemberRole::Member,
            Some(&owner.public_key().to_bytes()),
        )
        .await
        .expect("add member");
    f.state
        .refresh_member_channels(community, &pubkey, &mut cold)
        .await
        .expect("cold refresh");
    assert_eq!(
        named(&cold),
        Vec::new(),
        "a cold lookup's own read answers the refresh"
    );

    // Warm: the lookup answers from the cache, so the refresh reads.
    let mut warm = f
        .state
        .get_channel_access_cached(community, &pubkey)
        .await
        .expect("warm lookup");
    assert_eq!(
        named(&warm),
        Vec::new(),
        "the cached half predates the join"
    );
    f.state
        .refresh_member_channels(community, &pubkey, &mut warm)
        .await
        .expect("warm refresh");
    assert_eq!(
        named(&warm),
        [(channel, "system".to_owned())],
        "a cached half is read again"
    );
}

/// Store `event` straight into the database, past ingest, as old or
/// hand-written data would be.
async fn store_directly(f: &Fixture, channel: Uuid, event: &nostr::Event) {
    f.state
        .db
        .replace_addressable_event(Scope::Channel(f.tenant.community(), channel), event)
        .await
        .expect("store group state");
}

/// Group-state reads look rows up by the relay key, and system discovery lists
/// the reader's system channels by `d_tag`, on every read path. Results do
/// not change: clients cannot publish group state, and only system channels
/// carry `["t","system"]`. The rows stored here past ingest show which rows
/// each read can reach.
/// Mutation: drop the relay-key arm of `filter_to_query_params` → RED (the
/// stranger-signed row is read). Drop any `narrow_system_discovery` call (REQ,
/// `/query`, COUNT, `/count`) → RED on that path (the ordinary channel's row
/// tagged `system` is read). Leave `#p` out of its SQL tag match, or push
/// only a single `#p` value → RED (a newer open roster fills the page and a
/// matching roster is cut).
/// Remove group state from `is_relay_only_kind` → RED (a client publishes it).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn group_state_reads_by_relay_key_and_system_ids() {
    let f = fixture().await;
    let reader = Keys::generate();
    let other = Keys::generate();
    let joiner = Keys::generate();
    let stranger = Keys::generate();
    let reader_hex = reader.public_key().to_hex();

    let mine = create_channel(&f.state, &f.tenant, &reader, &[&["channel_type", "system"]]).await;
    let open = create_channel(&f.state, &f.tenant, &other, &[&["channel_type", "system"]]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &other,
        open,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the system channel");
    // A join republishes the open roster strictly after its last one, so it
    // is newer than the reader's roster and comes first in a page.
    publish(&f, &joiner, 9021, "", &[&["h", &open.to_string()]]).await;
    let ordinary = create_channel(&f.state, &f.tenant, &reader, &[]).await;
    let mine_meta = group_state_id(&f, mine, 39000).await;
    let open_meta = group_state_id(&f, open, 39000).await;
    let mine_roster = group_state_id(&f, mine, 39002).await;

    // Clients cannot publish group state.
    for kind in 39000..=39003u16 {
        let event = EventBuilder::new(Kind::Custom(kind), "")
            .tags([Tag::parse(["d", &mine.to_string()]).unwrap()])
            .sign_with_keys(&reader)
            .expect("sign");
        let refused = ingest_event(&f.state, &f.tenant, event, http_auth(&reader)).await;
        let error = match refused {
            Ok(_) => panic!("a client kind:{kind} was accepted"),
            Err(error) => format!("{error:?}"),
        };
        assert!(
            error.contains("relay-only"),
            "a client kind:{kind}: {error}"
        );
    }

    // A row another key signed, stored past ingest, is not group state.
    let forged = EventBuilder::new(Kind::Custom(39000), "")
        .tags([
            Tag::parse(["d", &mine.to_string()]).unwrap(),
            Tag::parse(["t", "system"]).unwrap(),
        ])
        .sign_with_keys(&stranger)
        .expect("sign");
    store_directly(&f, mine, &forged).await;
    let by_id = json!({"kinds": [39000], "#d": [mine.to_string()]});
    assert_eq!(
        req(&f, &reader, by_id.clone()).await,
        vec![mine_meta.clone()],
        "REQ #d"
    );
    assert_eq!(count(&f, &reader, by_id.clone()).await, 1, "COUNT #d");
    assert_eq!(
        bridge_ids(bridge(&f, &reader, "/query", json!([by_id])).await),
        vec![mine_meta.clone()],
        "/query #d"
    );

    // A relay-signed row tagged `system` on an ordinary channel is outside
    // the system channels, so discovery does not list it.
    let tagged = EventBuilder::new(Kind::Custom(39000), "")
        .tags([
            Tag::parse(["d", &ordinary.to_string()]).unwrap(),
            Tag::parse(["t", "system"]).unwrap(),
        ])
        .custom_created_at(nostr::Timestamp::now() + 120)
        .sign_with_keys(&f.state.relay_keypair)
        .expect("sign");
    store_directly(&f, ordinary, &tagged).await;
    let discovery = json!({"kinds": [39000], "#t": ["system"]});
    let expected = sorted(vec![mine_meta.clone(), open_meta.clone()]);
    assert_eq!(
        sorted(req(&f, &reader, discovery.clone()).await),
        expected,
        "REQ #t"
    );
    assert_eq!(count(&f, &reader, discovery.clone()).await, 2, "COUNT #t");
    assert_eq!(
        sorted(bridge_ids(
            bridge(&f, &reader, "/query", json!([discovery.clone()])).await
        )),
        expected,
        "/query #t"
    );
    assert_eq!(
        bridge_count(bridge(&f, &reader, "/count", json!([discovery])).await),
        2,
        "/count #t"
    );

    // The reader's own roster fills a one-row page, though the open
    // channel's roster is newer.
    let rosters = json!({"kinds": [39002], "#p": [reader_hex], "#t": ["system"], "limit": 1});
    assert_eq!(
        req(&f, &reader, rosters.clone()).await,
        vec![mine_roster.clone()],
        "REQ roster"
    );
    assert_eq!(
        bridge_ids(bridge(&f, &reader, "/query", json!([rosters])).await),
        vec![mine_roster.clone()],
        "/query roster"
    );

    // A reader with no system channel finds only the open one's metadata.
    let outsider = Keys::generate();
    assert_eq!(
        req(&f, &outsider, json!({"kinds": [39000], "#t": ["system"]})).await,
        vec![open_meta],
        "outsider #t"
    );
    assert!(
        req(
            &f,
            &outsider,
            json!({"kinds": [39002], "#p": [outsider.public_key().to_hex()], "#t": ["system"]})
        )
        .await
        .is_empty(),
        "outsider rosters"
    );

    // Every `#p` value is matched in SQL, before the limit. A newer open
    // system roster that names neither value must not fill the page.
    let third = Keys::generate();
    let newest = create_channel(&f.state, &f.tenant, &third, &[&["channel_type", "system"]]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &third,
        newest,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the newest system channel");
    // The DB accepts only a roster that matches membership, so build it as
    // the relay does and only move its timestamp.
    let newest_scope = Scope::Channel(f.tenant.community(), newest);
    let newest_record = f.state.db.get_channel(newest_scope).await.expect("channel");
    let newest_members = f
        .state
        .db
        .get_members(Scope::Channel(f.tenant.community(), newest))
        .await
        .expect("members");
    let newest_roster = EventBuilder::new(Kind::Custom(39002), "")
        .tags(
            buzz_db::channel::group_members_tags(
                &newest.to_string(),
                Some(&newest_record.identity()),
                &newest_members,
            )
            .expect("roster tags"),
        )
        .custom_created_at(nostr::Timestamp::now() + 180)
        .sign_with_keys(&f.state.relay_keypair)
        .expect("sign");
    store_directly(&f, newest, &newest_roster).await;
    let open_roster = group_state_id(&f, open, 39002).await;
    let either = json!({
        "kinds": [39002],
        "#p": [reader_hex, other.public_key().to_hex()],
        "#t": ["system"],
        "limit": 2,
    });
    let expected = sorted(vec![mine_roster, open_roster]);
    assert_eq!(
        sorted(req(&f, &reader, either.clone()).await),
        expected,
        "REQ two #p values"
    );
    assert_eq!(
        sorted(bridge_ids(
            bridge(&f, &reader, "/query", json!([either])).await
        )),
        expected,
        "/query two #p values"
    );
}

/// `/count` answers a writer's own member-list entry from the roster only for
/// the exact self-membership shape. A `#buzz-channel` value, which the parsed
/// filter drops, keeps the ordinary path, where a writer counts nothing.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_self_membership_count_ignores_filters_with_bridge_extensions() {
    let f = fixture().await;
    let owner = Keys::generate();
    let writer = Keys::generate();
    let channel = create_channel(&f.state, &f.tenant, &owner, &[&["visibility", "private"]]).await;
    super::group_state_postgres_tests::put_role(
        &f.state, &f.tenant, &owner, channel, &writer, "writer",
    )
    .await;
    let own_entry = json!({
        "kinds": [39002],
        "#d": [channel.to_string()],
        "#p": [writer.public_key().to_hex()],
    });
    assert_eq!(
        bridge_count(bridge(&f, &writer, "/count", json!([own_entry.clone()])).await),
        1,
        "the self-membership shape answers from the roster"
    );
    let mut limited = own_entry.clone();
    limited["limit"] = json!(1);
    assert_eq!(
        bridge_count(bridge(&f, &writer, "/count", json!([limited])).await),
        1,
        "a limit keeps the shortcut"
    );
    let mut scoped = own_entry;
    scoped["#buzz-channel"] = json!([channel.to_string()]);
    assert_eq!(
        bridge_count(bridge(&f, &writer, "/count", json!([scoped])).await),
        0,
        "a filter with a bridge extension takes the ordinary path"
    );
}
