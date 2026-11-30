//! Postgres-backed tests for community maintainers: kind:9034 grants, the
//! kind:9037 channel creation policy, and kind:9002 `official` channels.

use std::sync::Arc;

use buzz_core::community::CommunityGrant;
use buzz_core::TenantContext;
use buzz_db::event::EventQuery;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{
    community, edit_channel, group_state_tags, http_auth, req_event_ids, state,
};
use crate::handlers::ingest::ingest_event;
use crate::handlers::relay_admin::handle_relay_admin_event;
use crate::state::AppState;

fn sign(keys: &Keys, kind: u32, tags: Vec<Vec<String>>) -> Event {
    EventBuilder::new(Kind::Custom(kind as u16), "")
        .tags(tags.into_iter().map(|t| Tag::parse(t).expect("tag")))
        .allow_self_tagging()
        .sign_with_keys(keys)
        .expect("sign")
}

fn strs(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_owned()).collect()
}

async fn seed(state: &AppState, tenant: &TenantContext, keys: &Keys, role: &str) {
    state
        .db
        .add_relay_member(
            tenant.community(),
            &keys.public_key().to_hex(),
            role,
            None,
            &state.relay_keypair,
        )
        .await
        .expect("seed member");
    state
        .db
        .ensure_user(tenant.community(), keys.public_key().as_bytes())
        .await
        .expect("ensure user");
}

async fn set_grant(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    target: &Keys,
    grant: &str,
    enabled: bool,
) -> Result<(), String> {
    let event = sign(
        actor,
        buzz_core::kind::RELAY_ADMIN_SET_GRANT,
        vec![
            strs(&["p", &target.public_key().to_hex()]),
            strs(&["grant", grant, if enabled { "true" } else { "false" }]),
        ],
    );
    handle_relay_admin_event(tenant, state, &event)
        .await
        .map_err(|e| format!("{e:?}"))
}

async fn set_creation(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    policy: &str,
) -> Result<(), String> {
    let event = sign(
        actor,
        buzz_core::kind::RELAY_ADMIN_SET_COMMUNITY_SETTINGS,
        vec![strs(&["channel_creation", policy])],
    );
    handle_relay_admin_event(tenant, state, &event)
        .await
        .map_err(|e| format!("{e:?}"))
}

async fn grants(state: &AppState, tenant: &TenantContext, keys: &Keys) -> Vec<String> {
    state
        .db
        .get_relay_member(tenant.community(), &keys.public_key().to_hex())
        .await
        .expect("read member")
        .map(|m| m.grants)
        .unwrap_or_default()
}

/// Ingests a kind:9007 for a new channel with `extra` tags. Returns the
/// channel id, or the relay's refusal.
async fn try_create(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    channel_id: Uuid,
    extra: &[&[&str]],
) -> Result<Uuid, String> {
    let mut tags = vec![
        strs(&["h", &channel_id.to_string()]),
        strs(&["name", &format!("c-{}", channel_id.simple())]),
    ];
    tags.extend(extra.iter().map(|t| strs(t)));
    match ingest_event(state, tenant, sign(keys, 9007, tags), http_auth(keys)).await {
        Ok(result) if result.accepted => Ok(channel_id),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

async fn create(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    extra: &[&[&str]],
) -> Result<Uuid, String> {
    try_create(state, tenant, keys, Uuid::new_v4(), extra).await
}

async fn put_user(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    channel_id: Uuid,
    target: &Keys,
    role: &str,
) -> Result<(), String> {
    let event = sign(
        actor,
        9000,
        vec![
            strs(&["h", &channel_id.to_string()]),
            strs(&["p", &target.public_key().to_hex(), role]),
        ],
    );
    match ingest_event(state, tenant, event, http_auth(actor)).await {
        Ok(result) if result.accepted => Ok(()),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

async fn link_agent(state: &AppState, tenant: &TenantContext, agent: &Keys, owner: &Keys) {
    state
        .db
        .ensure_user(tenant.community(), agent.public_key().as_bytes())
        .await
        .expect("ensure agent");
    assert!(state
        .db
        .set_agent_owner(
            tenant.community(),
            agent.public_key().as_bytes(),
            owner.public_key().as_bytes(),
        )
        .await
        .expect("link agent"));
}

fn is_refusal(result: &Result<impl std::fmt::Debug, String>) -> bool {
    matches!(result, Err(message) if message.contains("may create shared channels"))
}

/// Owners and admins appoint maintainers; an admin cannot touch another
/// admin's grants; the target must be a member of the same community; and the
/// relay-signed roster lists the grant. A grant in one community gives
/// nothing in another, for the same pubkey.
/// Mutations: drop the role check from `set_relay_member_grant` → the admin
/// changes the other admin → RED; drop the grant tags from the roster → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn owners_and_admins_appoint_maintainers_within_their_community() {
    let state = state().await;
    let a = community(&state, "maintainers-a").await;
    let b = community(&state, "maintainers-b").await;
    let (owner, admin, other_admin, member, outsider) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    seed(&state, &a, &owner, "owner").await;
    seed(&state, &a, &admin, "admin").await;
    seed(&state, &a, &other_admin, "admin").await;
    seed(&state, &a, &member, "member").await;
    seed(&state, &b, &member, "member").await;

    set_grant(&state, &a, &admin, &member, "maintainer", true)
        .await
        .expect("admin appoints a member");
    assert_eq!(grants(&state, &a, &member).await, vec!["maintainer"]);
    assert!(
        grants(&state, &b, &member).await.is_empty(),
        "community B is untouched"
    );

    assert!(
        set_grant(&state, &a, &admin, &other_admin, "maintainer", true)
            .await
            .is_err()
    );
    assert!(grants(&state, &a, &other_admin).await.is_empty());
    set_grant(&state, &a, &owner, &other_admin, "maintainer", true)
        .await
        .expect("owner appoints an admin");
    assert!(set_grant(&state, &a, &admin, &owner, "maintainer", true)
        .await
        .is_err());
    assert!(set_grant(&state, &a, &member, &admin, "maintainer", true)
        .await
        .is_err());
    assert!(
        set_grant(&state, &a, &owner, &outsider, "maintainer", true)
            .await
            .is_err(),
        "a non-member cannot be appointed"
    );
    assert!(state
        .db
        .get_relay_member(a.community(), &outsider.public_key().to_hex())
        .await
        .expect("read")
        .is_none());

    let roster = state
        .db
        .query_events(&EventQuery {
            kinds: Some(vec![buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST as i32]),
            limit: Some(1),
            ..EventQuery::for_community(a.community())
        })
        .await
        .expect("roster");
    let tags: Vec<Vec<String>> = roster[0]
        .event
        .tags
        .iter()
        .map(|t| t.as_slice().to_vec())
        .collect();
    assert!(tags.contains(&strs(&[
        "grant",
        &member.public_key().to_hex(),
        "maintainer"
    ])));
    assert!(tags.contains(&strs(&["member", &member.public_key().to_hex(), "member"])));

    set_grant(&state, &a, &admin, &member, "maintainer", false)
        .await
        .expect("admin revokes");
    assert!(grants(&state, &a, &member).await.is_empty());
    set_grant(
        &state,
        &a,
        &admin,
        &member,
        CommunityGrant::Moderator.as_str(),
        true,
    )
    .await
    .expect("moderator is independent");
    assert_eq!(grants(&state, &a, &member).await, vec!["moderator"]);
}

/// The default policy keeps every member's creation rights. Under
/// `maintainers` an ordinary member may still make DMs and personal private
/// channels (alone, or with their own agents), but not an open channel or one
/// that starts with another person, member or guest. Maintainers and admins
/// may. The policy is per community.
/// Mutation: drop `shared_creation_restricted` from the 9007 `NewChannel` →
/// the member's open channel is created → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn restricted_creation_allows_only_personal_channels_for_members() {
    let state = state().await;
    let a = community(&state, "creation-a").await;
    let b = community(&state, "creation-b").await;
    let (admin, maintainer, member, friend, agent) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    for tenant in [&a, &b] {
        seed(&state, tenant, &admin, "admin").await;
        seed(&state, tenant, &maintainer, "member").await;
        seed(&state, tenant, &member, "member").await;
        seed(&state, tenant, &friend, "member").await;
    }
    link_agent(&state, &a, &agent, &member).await;
    set_grant(&state, &a, &admin, &maintainer, "maintainer", true)
        .await
        .expect("appoint");

    create(&state, &a, &member, &[])
        .await
        .expect("default policy: members create open channels");
    assert!(set_creation(&state, &a, &member, "maintainers")
        .await
        .is_err());
    set_creation(&state, &a, &admin, "maintainers")
        .await
        .expect("admin restricts");

    let friend_hex = friend.public_key().to_hex();
    let agent_hex = agent.public_key().to_hex();
    assert!(is_refusal(&create(&state, &a, &member, &[]).await));
    assert!(is_refusal(
        &create(
            &state,
            &a,
            &member,
            &[&["visibility", "private"], &["p", &friend_hex]]
        )
        .await
    ));
    create(
        &state,
        &a,
        &member,
        &[&["visibility", "private"], &["t", "buzz.solo"]],
    )
    .await
    .expect("a Solo");
    create(
        &state,
        &a,
        &member,
        &[&["visibility", "private"], &["p", &agent_hex]],
    )
    .await
    .expect("a private channel with the member's own agent");
    create(
        &state,
        &a,
        &member,
        &[&["channel_type", "dm"], &["p", &friend_hex]],
    )
    .await
    .expect("a DM");
    create(&state, &a, &maintainer, &[])
        .await
        .expect("maintainer");
    create(&state, &a, &admin, &[]).await.expect("admin");

    // The same channel UUID and pubkey in another community follow that
    // community's default policy.
    let shared_id = Uuid::new_v4();
    assert!(is_refusal(
        &try_create(&state, &a, &member, shared_id, &[]).await
    ));
    try_create(&state, &b, &member, shared_id, &[])
        .await
        .expect("community B keeps member creation");
}

/// Under `maintainers`, a personal channel turns shared when it is opened or
/// admits its first outside reader, guest included; both are refused for an
/// ordinary member and allowed for a maintainer. Relabelling a Solo stays
/// allowed, and a channel already shared before the restriction keeps its
/// membership changes.
/// Mutations: drop the visibility check from `apply_channel_metadata_event`
/// or `would_make_shared` from `put_members_with_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn restricted_creation_gates_converting_personal_channels() {
    let state = state().await;
    let tenant = community(&state, "conversion").await;
    let (owner, maintainer, member, friend, other) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &maintainer, "member").await;
    for keys in [&member, &friend, &other] {
        seed(&state, &tenant, keys, "member").await;
    }
    set_grant(&state, &tenant, &owner, &maintainer, "maintainer", true)
        .await
        .expect("appoint");
    let already_shared = create(
        &state,
        &tenant,
        &member,
        &[
            &["visibility", "private"],
            &["p", &friend.public_key().to_hex()],
        ],
    )
    .await
    .expect("shared before the restriction");
    set_creation(&state, &tenant, &owner, "maintainers")
        .await
        .expect("restrict");

    let solo = create(
        &state,
        &tenant,
        &member,
        &[&["visibility", "private"], &["t", "buzz.solo"]],
    )
    .await
    .expect("Solo");
    edit_channel(&state, &tenant, &member, solo, &[&["t", "project"]])
        .await
        .expect("relabel a Solo with no other reader");
    assert!(is_refusal(
        &edit_channel(&state, &tenant, &member, solo, &[&["visibility", "open"]]).await
    ));
    for role in ["member", "guest"] {
        assert!(is_refusal(
            &put_user(&state, &tenant, &member, solo, &friend, role).await
        ));
    }
    assert!(state
        .db
        .get_member_role(tenant.community(), solo, &friend.public_key().to_bytes())
        .await
        .expect("role")
        .is_none());

    put_user(&state, &tenant, &member, already_shared, &other, "member")
        .await
        .expect("an already shared channel keeps membership changes");

    let maintainers_solo = create(&state, &tenant, &maintainer, &[&["visibility", "private"]])
        .await
        .expect("maintainer's private channel");
    put_user(
        &state,
        &tenant,
        &maintainer,
        maintainers_solo,
        &friend,
        "guest",
    )
    .await
    .expect("a maintainer may share");
    let maintainers_other = create(&state, &tenant, &maintainer, &[&["visibility", "private"]])
        .await
        .expect("maintainer's second private channel");
    edit_channel(
        &state,
        &tenant,
        &maintainer,
        maintainers_other,
        &[&["visibility", "open"]],
    )
    .await
    .expect("a maintainer may open");
}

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
