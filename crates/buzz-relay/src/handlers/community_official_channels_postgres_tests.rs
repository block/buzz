//! Postgres-backed tests for official channels: kind:9002 `official`, its
//! NIP-32 labels on kind:39000 and `#l` discovery.

use std::time::Duration;

use buzz_db::Scope;
use nostr::Keys;
use uuid::Uuid;

use crate::handlers::community_grants_postgres_tests::{
    create, lock_membership_list, seed, set_grant, strs, try_create,
};
use crate::handlers::group_state_postgres_tests::{
    community, edit_channel, group_state_tags, req_event_ids, state,
};
/// A maintainer marks an open, listed channel official without any channel
/// role. kind:39000 then carries the NIP-32 labels, a never-joined member
/// finds it with one `#l` read even behind a page of newer channels, and
/// nothing about membership changes. Ordinary members cannot set it, a
/// combined event cannot launder channel-admin tags, private and unlisted
/// channels are refused, and the same channel UUID in another community is
/// unaffected.
/// Mutations: drop `#l` from `group_state_tag_values` → the official channel
/// falls outside the page → RED; drop the `official` authority check → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn maintainers_designate_official_channels_members_can_find() {
    let state = state().await;
    let a = community(&state, "official-a").await;
    let b = community(&state, "official-b").await;
    let (owner, maintainer, creator, newcomer) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    for tenant in [&a, &b] {
        seed(&state, tenant, &owner, "owner").await;
        seed(&state, tenant, &maintainer, "member").await;
        seed(&state, tenant, &creator, "member").await;
    }
    set_grant(&state, &a, &owner, &maintainer, "maintainer", true)
        .await
        .expect("appoint");

    let channel_id = Uuid::new_v4();
    try_create(&state, &a, &creator, channel_id, &[])
        .await
        .expect("A");
    try_create(&state, &b, &creator, channel_id, &[])
        .await
        .expect("B, same UUID");
    let members_before = state
        .db
        .get_members(Scope::Channel(a.community(), channel_id))
        .await
        .expect("members")
        .len();

    assert!(
        edit_channel(&state, &a, &creator, channel_id, &[&["official", "true"]])
            .await
            .is_err()
    );
    assert!(edit_channel(
        &state,
        &a,
        &maintainer,
        channel_id,
        &[&["official", "true"], &["name", "hijacked"]]
    )
    .await
    .is_err());
    edit_channel(
        &state,
        &a,
        &maintainer,
        channel_id,
        &[&["official", "true"]],
    )
    .await
    .expect("maintainer marks official");

    let labels = |tags: Vec<Vec<String>>| {
        tags.into_iter()
            .filter(|t| t[0] == "L" || t[0] == "l")
            .collect::<Vec<_>>()
    };
    assert_eq!(
        labels(group_state_tags(&state, &a, channel_id, 39000).await),
        vec![
            strs(&["L", "buzz.community"]),
            strs(&["l", "official", "buzz.community"])
        ]
    );
    assert!(labels(group_state_tags(&state, &b, channel_id, 39000).await).is_empty());
    assert_eq!(
        state
            .db
            .get_members(Scope::Channel(a.community(), channel_id))
            .await
            .expect("members")
            .len(),
        members_before,
        "designation joins nobody"
    );
    assert!(state
        .db
        .get_member_role(
            Scope::Channel(a.community(), channel_id),
            &maintainer.public_key().to_bytes()
        )
        .await
        .expect("role")
        .is_none());

    seed(&state, &a, &newcomer, "member").await;
    // Group-state rows in the same second sort by id; start the newer
    // channels in the next second so each is strictly newer.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    for _ in 0..3 {
        create(&state, &a, &creator, &[])
            .await
            .expect("newer channel");
    }
    let official_read = serde_json::json!({"kinds": [39000], "#l": ["official"], "limit": 1});
    let expected = vec![
        crate::handlers::group_state_postgres_tests::metadata_event_id(&state, &a, channel_id)
            .await,
    ];
    assert_eq!(
        req_event_ids(&state, &a, &newcomer, official_read.clone()).await,
        expected
    );
    let namespace_read =
        serde_json::json!({"kinds": [39000], "#L": ["buzz.community"], "limit": 1});
    assert_eq!(
        req_event_ids(&state, &a, &newcomer, namespace_read).await,
        expected
    );
    assert!(req_event_ids(&state, &b, &newcomer, official_read.clone())
        .await
        .is_empty());

    edit_channel(&state, &a, &creator, channel_id, &[&["archived", "true"]])
        .await
        .expect("channel owner archives");
    set_grant(&state, &a, &owner, &creator, "maintainer", true)
        .await
        .expect("channel owner also becomes a community maintainer");
    assert!(edit_channel(
        &state,
        &a,
        &creator,
        channel_id,
        &[&["official", "false"], &["about", "archived edit"]],
    )
    .await
    .is_err());
    assert!(edit_channel(
        &state,
        &a,
        &maintainer,
        channel_id,
        &[&["official", "true"]]
    )
    .await
    .is_err());
    edit_channel(
        &state,
        &a,
        &maintainer,
        channel_id,
        &[&["official", "false"]],
    )
    .await
    .expect("maintainer clears Official while archived");
    let archived_channel = state
        .db
        .get_channel(Scope::Channel(a.community(), channel_id))
        .await
        .expect("read archived channel");
    assert!(archived_channel.archived_at.is_some());
    assert!(!archived_channel.official);
    edit_channel(&state, &a, &creator, channel_id, &[&["archived", "false"]])
        .await
        .expect("channel owner restores");
    assert!(req_event_ids(&state, &a, &newcomer, official_read)
        .await
        .is_empty());

    let private = create(&state, &a, &creator, &[&["visibility", "private"]])
        .await
        .expect("private");
    assert!(
        edit_channel(&state, &a, &maintainer, private, &[&["official", "true"]])
            .await
            .is_err()
    );
    let unlisted = create(&state, &a, &creator, &[&["unlisted", "true"]])
        .await
        .expect("unlisted");
    assert!(
        edit_channel(&state, &a, &maintainer, unlisted, &[&["official", "true"]])
            .await
            .is_err()
    );
}

async fn wait_for_membership_lock_waiters(pool: &sqlx::PgPool, key: i64, expected: i64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                 AND objsubid = 1 AND ((classid::bigint << 32) | objid::bigint) = $1",
            )
            .bind(key)
            .fetch_one(pool)
            .await
            .expect("read membership-list lock waiters");
            if waiting == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {expected} membership-list lock waiters"));
}

/// The official edit passes validation while the grant is still active, then
/// sees the revoke that queued for the membership-list lock first.
/// Mutation: drop the authority recheck from `apply_channel_metadata_event`
/// → the edit commits with the grant already revoked → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_official_edit_queued_after_a_revoke_is_refused() {
    let state = state().await;
    let tenant = community(&state, "official-race").await;
    let (owner, maintainer, creator) = (Keys::generate(), Keys::generate(), Keys::generate());
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &maintainer, "member").await;
    seed(&state, &tenant, &creator, "member").await;
    set_grant(&state, &tenant, &owner, &maintainer, "maintainer", true)
        .await
        .expect("appoint");
    let channel_id = create(&state, &tenant, &creator, &[]).await.expect("open");

    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("pool");
    let mut holder = pool.begin().await.expect("begin lock holder");
    lock_membership_list(&mut holder, &state, &tenant).await;
    let key: i64 = sqlx::query_scalar("SELECT hashtextextended('nip43-roster:' || $1::text, 0)")
        .bind(tenant.community().as_uuid())
        .fetch_one(&pool)
        .await
        .expect("community-wide membership-list lock key");
    let revoke = tokio::spawn({
        let (state, tenant, maintainer) = (state.clone(), tenant.clone(), maintainer.clone());
        async move { set_grant(&state, &tenant, &owner, &maintainer, "maintainer", false).await }
    });
    wait_for_membership_lock_waiters(&pool, key, 1).await;

    let designate = tokio::spawn({
        let (state, tenant, maintainer) = (state.clone(), tenant.clone(), maintainer.clone());
        async move {
            edit_channel(
                &state,
                &tenant,
                &maintainer,
                channel_id,
                &[&["official", "true"]],
            )
            .await
        }
    });
    wait_for_membership_lock_waiters(&pool, key, 2).await;
    holder.commit().await.expect("release membership-list lock");
    tokio::time::timeout(Duration::from_secs(10), revoke)
        .await
        .expect("revoke completes after releasing the lock")
        .expect("revoke task")
        .expect("revoke grant");
    let refusal = tokio::time::timeout(Duration::from_secs(10), designate)
        .await
        .expect("edit completes after releasing the lock")
        .expect("edit task")
        .expect_err("edit refused after the revoke");
    assert!(refusal.contains("community authority changed"), "{refusal}");
    assert!(
        !state
            .db
            .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_id))
            .await
            .expect("channel")
            .official
    );
}
