//! The push-wakes read over the production router.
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
}

impl Fixture {
    async fn new() -> Self {
        let state = bridge_handler_test_state()
            .await
            .expect("Postgres and Redis");
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let host = format!("push-wakes-{}.local", Uuid::new_v4());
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
        let community = crate::tenant::bind_community(&state.db, &host)
            .await
            .unwrap()
            .community();
        Self {
            state,
            pool,
            host,
            community,
        }
    }

    async fn channel(&self, visibility: &str, members: &[&Keys]) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO channels(community_id,id,name,visibility,channel_type,created_by) VALUES($1,$2,$2::text,$3::channel_visibility,'stream',$4)")
            .bind(self.community.as_uuid()).bind(id).bind(visibility)
            .bind(members[0].public_key().as_bytes().as_slice())
            .execute(&self.pool).await.unwrap();
        for (i, member) in members.iter().enumerate() {
            sqlx::query("INSERT INTO channel_members(community_id,channel_id,pubkey,role) VALUES($1,$2,$3,$4::member_role)")
                .bind(self.community.as_uuid()).bind(id)
                .bind(member.public_key().as_bytes().as_slice())
                .bind(if i == 0 { "owner" } else { "member" })
                .execute(&self.pool).await.unwrap();
        }
        id
    }

    async fn request(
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

    async fn message(&self, author: &Keys, channel: Uuid, tags: &[&[&str]]) -> Event {
        let mut all = vec![Tag::parse(["h", &channel.to_string()]).unwrap()];
        for tag in tags {
            all.push(Tag::parse(tag.iter().copied()).unwrap());
        }
        let event = EventBuilder::new(Kind::Custom(9), "hello")
            .tags(all)
            .sign_with_keys(author)
            .unwrap();
        let (status, body) = self.request(author, "/events", json!(event)).await;
        assert!(status.is_success(), "{status}: {body}");
        assert_eq!(body["accepted"], true, "{body}");
        event
    }

    /// A wake for `event` in `reader`'s outbox.
    async fn wake(&self, reader: &Keys, event: &Event, state: &str, expires_in: i64) {
        sqlx::query(
            "INSERT INTO push_wake_outbox (community_id, author, installation_id, lease_generation, \
             endpoint_hash, event_id, class, expires_at, state) \
             VALUES ($1, $2, 'phone', 1, $3, $4, 'default', \
                     EXTRACT(EPOCH FROM now())::bigint + $5, $6)",
        )
        .bind(self.community.as_uuid())
        .bind(reader.public_key().as_bytes().as_slice())
        .bind(rand::random::<[u8; 32]>().as_slice())
        .bind(event.id.as_bytes().as_slice())
        .bind(expires_in)
        .bind(state)
        .execute(&self.pool)
        .await
        .unwrap();
    }
}

fn ids(body: &Value) -> Vec<String> {
    body.as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_owned())
        .collect()
}

/// A reader's push-wakes read returns the events of their own recent,
/// delivered or sending wakes that do not `p`-tag them, through every
/// ordinary read gate: not one that mentions them, has expired, is still
/// pending, is in a channel they cannot read, or is another reader's.
/// Mutations: drop the `p` exclusion, the expiry or state filter, or read
/// the ids without the ordinary gates → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn push_wakes_return_a_readers_own_group_only_wakes() {
    let f = Fixture::new().await;
    let (alice, bob, carol) = (Keys::generate(), Keys::generate(), Keys::generate());
    let open = f.channel("open", &[&alice, &bob]).await;
    let private = f.channel("private", &[&alice]).await;
    let me = bob.public_key().to_hex();
    let other = carol.public_key().to_hex();

    let group_only = f.message(&alice, open, &[&["p", &other]]).await;
    let mentioned = f.message(&alice, open, &[&["p", &me]]).await;
    let expired = f.message(&alice, open, &[]).await;
    let pending = f.message(&alice, open, &[]).await;
    let unreadable = f.message(&alice, private, &[]).await;
    let theirs = f.message(&alice, open, &[]).await;
    f.wake(&bob, &group_only, "delivered", 3600).await;
    f.wake(&bob, &mentioned, "delivered", 3600).await;
    f.wake(&bob, &expired, "delivered", -1).await;
    f.wake(&bob, &pending, "pending", 3600).await;
    f.wake(&bob, &unreadable, "sending", 3600).await;
    f.wake(&carol, &theirs, "delivered", 3600).await;

    let (status, body) = f.request(&bob, "/query", json!([{"push_wakes": 1}])).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(ids(&body), vec![group_only.id.to_hex()]);

    // Many newer direct mentions do not crowd an older group mention out of
    // a limited read: they are left out before the limit.
    for n in 0..25 {
        let direct = f
            .message(&alice, open, &[&["p", &me], &["t", &n.to_string()]])
            .await;
        f.wake(&bob, &direct, "delivered", 3600).await;
    }
    let (status, body) = f
        .request(&bob, "/query", json!([{"push_wakes": 1, "limit": 20}]))
        .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(ids(&body), vec![group_only.id.to_hex()]);

    // A workflow message that also mentions the reader directly is a direct
    // mention (only its owner-attribution `p` is not), so many newer ones do
    // not crowd out the older group-only wakes either.
    for n in 0..25 {
        let workflow = f
            .message(
                &alice,
                open,
                &[
                    &["buzz:workflow", "true"],
                    &["p", &me],
                    &["t", &format!("w{n}")],
                ],
            )
            .await;
        f.wake(&bob, &workflow, "delivered", 3600).await;
    }
    let (status, body) = f
        .request(&bob, "/query", json!([{"push_wakes": 1, "limit": 20}]))
        .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(ids(&body), vec![group_only.id.to_hex()]);

    // Wakes the read-back would drop take no place in the limit either:
    // deleted direct mentions, and wakes for kinds no group is mentioned in.
    for n in 0..25 {
        let gone = f
            .message(&alice, open, &[&["p", &me], &["t", &format!("d{n}")]])
            .await;
        f.wake(&bob, &gone, "delivered", 3600).await;
        sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(f.community.as_uuid())
            .bind(gone.id.as_bytes().as_slice())
            .execute(&f.pool)
            .await
            .unwrap();
        // One reaction per target, so each is a new event.
        let target = f.message(&alice, open, &[&["t", &format!("x{n}")]]).await;
        let reaction = EventBuilder::new(Kind::Custom(7), "+")
            .tags([
                Tag::parse(["h", &open.to_string()]).unwrap(),
                Tag::parse(["e", &target.id.to_hex()]).unwrap(),
            ])
            .sign_with_keys(&alice)
            .unwrap();
        let (status, body) = f.request(&alice, "/events", json!(reaction)).await;
        assert!(status.is_success(), "{status}: {body}");
        assert_eq!(body["accepted"], true, "{body}");
        f.wake(&bob, &reaction, "delivered", 3600).await;
    }
    let (status, body) = f
        .request(&bob, "/query", json!([{"push_wakes": 1, "limit": 20}]))
        .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(ids(&body), vec![group_only.id.to_hex()]);

    // Only a tag named `p` whose first value is the reader mentions them: an
    // event that carries their key under another tag (or after `p` in one)
    // is still a group-only wake and is returned.
    let odd = f.message(&alice, open, &[&["x", "p", &me]]).await;
    f.wake(&bob, &odd, "delivered", 3600).await;
    let (status, body) = f
        .request(&bob, "/query", json!([{"push_wakes": 1, "limit": 20}]))
        .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(ids(&body), vec![odd.id.to_hex(), group_only.id.to_hex()]);

    // Nobody's wakes are an empty answer.
    let (status, body) = f
        .request(&Keys::generate(), "/query", json!([{"push_wakes": 1}]))
        .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(ids(&body), Vec::<String>::new());

    // A request outside the contract is refused.
    for bad in [
        json!([{"push_wakes": 1, "limit": 0}]),
        json!([{"push_wakes": 1, "limit": 51}]),
        json!([{"push_wakes": 2}]),
        json!([{"push_wakes": 1, "kinds": [9]}]),
        json!([{"push_wakes": 1}, {"push_wakes": 1}]),
    ] {
        let (status, body) = f.request(&bob, "/query", bad.clone()).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
}

/// Wakes the ordinary read gates drop take no place in the limit: a reader
/// who left a channel after twenty newer group-only wakes in it still gets
/// an older one they can read. Mutation: count a wake before the ordinary
/// read (or page only once) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn wakes_the_read_gates_drop_do_not_crowd_out_readable_ones() {
    let f = Fixture::new().await;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    let open = f.channel("open", &[&alice, &bob]).await;
    let left = f.channel("private", &[&alice, &bob]).await;

    let readable = f.message(&alice, open, &[]).await;
    f.wake(&bob, &readable, "delivered", 3600).await;
    for n in 0..20 {
        let hidden = f.message(&alice, left, &[&["t", &n.to_string()]]).await;
        f.wake(&bob, &hidden, "delivered", 3600).await;
    }
    sqlx::query(
        "DELETE FROM channel_members WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(left)
    .bind(bob.public_key().as_bytes().as_slice())
    .execute(&f.pool)
    .await
    .unwrap();

    let (status, body) = f
        .request(&bob, "/query", json!([{"push_wakes": 1, "limit": 20}]))
        .await;
    assert!(status.is_success(), "{status}: {body}");
    assert_eq!(ids(&body), vec![readable.id.to_hex()]);
}
