//! Postgres-backed tests for official channels: kind:9002 `official`, its
//! NIP-32 labels on kind:39000 and `#l` discovery.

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
        .get_members(a.community(), channel_id)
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
            .get_members(a.community(), channel_id)
            .await
            .expect("members")
            .len(),
        members_before,
        "designation joins nobody"
    );
    assert!(state
        .db
        .get_member_role(
            a.community(),
            channel_id,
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
    assert!(req_event_ids(&state, &b, &newcomer, official_read.clone())
        .await
        .is_empty());

    edit_channel(
        &state,
        &a,
        &maintainer,
        channel_id,
        &[&["official", "false"]],
    )
    .await
    .expect("maintainer clears official");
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

/// `official` authority is decided again at commit, under the membership-list
/// lock: an official-only edit racing a revoke waits for it and is then
/// refused.
/// Mutation: drop the authority recheck from `apply_channel_metadata_event`
/// → the edit commits with the grant already revoked → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_official_edit_racing_a_revoke_is_refused() {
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
    let mut revoke = pool.begin().await.expect("begin");
    sqlx::query(
        "UPDATE relay_members SET grants = array_remove(grants, 'maintainer') \
         WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(maintainer.public_key().to_hex())
    .execute(&mut *revoke)
    .await
    .expect("revoke");
    lock_membership_list(&mut revoke, &state, &tenant).await;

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
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!designate.is_finished(), "the edit waits for the revoke");
    revoke.commit().await.expect("commit");
    assert!(designate.await.expect("edit task").is_err());
    assert!(
        !state
            .db
            .get_channel_for_event_write(tenant.community(), channel_id)
            .await
            .expect("channel")
            .official
    );
}
