//! Postgres-backed tests for groups (`channel_type = group`) through the
//! real ingest and REQ paths: a group is open with `admin_adds` on, holds
//! only people, takes no posts, has a name no other group has, and is read
//! only by naming it or with `#t:["group"]`.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::json;
use uuid::Uuid;

use super::group_state_postgres_tests::{
    community, create_channel, edit_channel, group_state_tags, http_auth, make_group,
    metadata_event_id, req_event_ids, state, try_make_group,
};
use super::groups::{
    GROUP_ADMIN_ADDS_REQUIRED, GROUP_CREATION_OFF, GROUP_MUST_BE_LISTED, GROUP_MUST_BE_OPEN,
    GROUP_NEVER_EXPIRES, GROUP_PEOPLE_ONLY, GROUP_TAKES_NO_POSTS,
};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

/// Ingest an event that `keys` signs; `Err` carries the refusal.
async fn try_publish(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    kind: u16,
    tags: &[&[&str]],
) -> Result<(), String> {
    let tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).expect("tag"))
        .collect();
    let event = EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign");
    match ingest_event(state, tenant, event, http_auth(keys)).await {
        Ok(result) if result.accepted => Ok(()),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// Try a kind:9007 group create with `extra` tags; returns its channel ID.
async fn try_create_group(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    extra: &[&[&str]],
) -> (Uuid, Result<(), String>) {
    let id = Uuid::new_v4();
    let h = id.to_string();
    let name = format!("group-{}", id.simple());
    let (h_tag, name_tag) = (["h", h.as_str()], ["name", name.as_str()]);
    let mut tags: Vec<&[&str]> = vec![&h_tag, &name_tag, &["channel_type", "group"]];
    tags.extend_from_slice(extra);
    (id, try_publish(state, tenant, keys, 9007, &tags).await)
}

/// A person, and an agent whose NIP-OA owner the relay has recorded.
async fn person_and_agent(state: &AppState, tenant: &TenantContext) -> (Keys, Keys) {
    let (owner, agent) = (Keys::generate(), Keys::generate());
    for keys in [&owner, &agent] {
        state
            .db
            .ensure_user(
                buzz_db::Scope::Home(tenant.community()),
                keys.public_key().as_bytes(),
            )
            .await
            .expect("ensure user");
    }
    state
        .db
        .set_agent_owner(
            buzz_db::Scope::Home(tenant.community()),
            agent.public_key().as_bytes(),
            owner.public_key().as_bytes(),
        )
        .await
        .expect("set agent owner");
    (owner, agent)
}

fn has_marker(tags: &[Vec<String>], name: &str) -> bool {
    tags.iter()
        .any(|tag| tag.first().map(String::as_str) == Some(name))
}

fn refused_with(result: Result<(), String>, reason: &str) {
    match result {
        Err(message) => assert!(message.contains(reason), "{message:?} lacks {reason:?}"),
        Ok(()) => panic!("accepted; expected {reason:?}"),
    }
}

/// A group is open and listed with `admin_adds` on, whatever the create
/// leaves out, and neither a create nor an edit can make it private or
/// unlisted, give it a `ttl`, or turn `admin_adds` off. Other edits still
/// work, and so does asking for `admin_adds` by tag, at create or by edit.
/// Mutation: drop `create_admin_adds` from ingest, or `tag_error` from the
/// kind:9002 validation, or drop `Group` from the store's
/// `ADMIN_ADDS_CHANNEL_TYPES` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_is_always_open_and_admin_adds() {
    let state = state().await;
    let tenant = community(&state, "groups-shape").await;
    let creator = Keys::generate();

    let group = make_group(&state, &tenant, &creator, &[]).await;
    let tags = group_state_tags(&state, &tenant, group, 39000).await;
    assert!(has_marker(&tags, "public"), "{tags:?}");
    assert!(has_marker(&tags, "admin_adds"), "{tags:?}");
    assert!(has_marker(&tags, "restricted"), "{tags:?}");
    assert!(has_marker(&tags, "closed"), "{tags:?}");
    assert!(!has_marker(&tags, "hidden"), "{tags:?}");
    let first_t = tags
        .iter()
        .find(|tag| tag[0] == "t")
        .map(|tag| tag[1].as_str());
    assert_eq!(first_t, Some("group"), "{tags:?}");

    // Groups are among the types the store lets keep `admin_adds` on, so
    // asking for it, at create or by edit, is accepted.
    let (asked, created) =
        try_create_group(&state, &tenant, &creator, &[&["admin_adds", "true"]]).await;
    created.expect("create a group that asks for admin_adds");
    let tags = group_state_tags(&state, &tenant, asked, 39000).await;
    assert!(has_marker(&tags, "admin_adds"), "{tags:?}");
    edit_channel(&state, &tenant, &creator, asked, &[&["admin_adds", "true"]])
        .await
        .expect("re-assert admin_adds on a group");

    refused_with(
        try_create_group(&state, &tenant, &creator, &[&["visibility", "private"]])
            .await
            .1,
        GROUP_MUST_BE_OPEN,
    );
    for (tag, reason) in [
        (["admin_adds", "false"], GROUP_ADMIN_ADDS_REQUIRED),
        (["unlisted", "true"], GROUP_MUST_BE_LISTED),
        (["ttl", "3600"], GROUP_NEVER_EXPIRES),
    ] {
        refused_with(
            try_create_group(&state, &tenant, &creator, &[&tag]).await.1,
            reason,
        );
    }
    // A label cannot pose as the group type.
    refused_with(
        try_create_group(&state, &tenant, &creator, &[&["t", "group"]])
            .await
            .1,
        "a label cannot be a channel type name",
    );

    refused_with(
        edit_channel(
            &state,
            &tenant,
            &creator,
            group,
            &[&["visibility", "private"]],
        )
        .await,
        GROUP_MUST_BE_OPEN,
    );
    for (tag, reason) in [
        (["admin_adds", "false"], GROUP_ADMIN_ADDS_REQUIRED),
        (["unlisted", "true"], GROUP_MUST_BE_LISTED),
        (["ttl", "3600"], GROUP_NEVER_EXPIRES),
    ] {
        refused_with(
            edit_channel(&state, &tenant, &creator, group, &[&tag]).await,
            reason,
        );
    }
    edit_channel(
        &state,
        &tenant,
        &creator,
        group,
        &[
            &["name", "design-reviewers"],
            &["about", "People who review designs"],
        ],
    )
    .await
    .expect("rename the group");
    let tags = group_state_tags(&state, &tenant, group, 39000).await;
    assert!(
        tags.contains(&vec!["name".into(), "design-reviewers".into()]),
        "{tags:?}"
    );
    assert!(has_marker(&tags, "admin_adds"), "{tags:?}");
}

/// Only people are members: an agent cannot create a group, start one with
/// an agent in it, or be added with kind:9000, and nobody can be added with
/// the `bot` role. Only owners and admins add people, and nobody joins on
/// their own.
/// Mutation: drop `require_people` from the kind:9007 validation, or
/// `put_error` from `validate_put_user`, or let `create_channel_type` take
/// the first `channel_type` tag → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_holds_only_people_added_by_its_admins() {
    let state = state().await;
    let tenant = community(&state, "groups-people").await;
    let (owner, agent) = person_and_agent(&state, &tenant).await;
    let (person, other) = (Keys::generate(), Keys::generate());
    let agent_hex = agent.public_key().to_hex();

    refused_with(
        try_create_group(&state, &tenant, &agent, &[]).await.1,
        GROUP_PEOPLE_ONLY,
    );
    refused_with(
        try_create_group(&state, &tenant, &owner, &[&["p", &agent_hex]])
            .await
            .1,
        GROUP_PEOPLE_ONLY,
    );

    // A bare or repeated `channel_type` tag cannot hide a group from the
    // people-only check: the create is refused, whoever sends it.
    let bare: &[&str] = &["channel_type"];
    let group_type: &[&str] = &["channel_type", "group"];
    let stream_type: &[&str] = &["channel_type", "stream"];
    for (keys, channel_type_tags) in [
        (&agent, [bare, group_type]),
        (&owner, [group_type, stream_type]),
    ] {
        let h = Uuid::new_v4().to_string();
        let name = format!("group-{}", Uuid::new_v4().simple());
        let (h_tag, name_tag) = (["h", h.as_str()], ["name", name.as_str()]);
        let mut tags: Vec<&[&str]> = vec![&h_tag, &name_tag];
        tags.extend_from_slice(&channel_type_tags);
        refused_with(
            try_publish(&state, &tenant, keys, 9007, &tags).await,
            "channel_type",
        );
    }

    let person_hex = person.public_key().to_hex();
    let group = make_group(&state, &tenant, &owner, &[&person]).await;
    let h = group.to_string();

    refused_with(
        try_publish(
            &state,
            &tenant,
            &owner,
            9000,
            &[&["h", &h], &["p", &agent_hex]],
        )
        .await,
        GROUP_PEOPLE_ONLY,
    );
    let other_hex = other.public_key().to_hex();
    refused_with(
        try_publish(
            &state,
            &tenant,
            &owner,
            9000,
            &[&["h", &h], &["p", &other_hex, "bot"]],
        )
        .await,
        GROUP_PEOPLE_ONLY,
    );
    // A member who is not an admin cannot add anyone, and nobody self-joins.
    assert!(
        try_publish(
            &state,
            &tenant,
            &person,
            9000,
            &[&["h", &h], &["p", &other_hex]]
        )
        .await
        .is_err(),
        "a plain member added someone"
    );
    assert!(
        try_publish(&state, &tenant, &other, 9021, &[&["h", &h]])
            .await
            .is_err(),
        "a non-member joined on their own"
    );
    // A non-member cannot write a no-op kind:9000 into the group either:
    // naming a current member with no role changes nothing, but the event
    // would still be stored and fanned out.
    let stranger = Keys::generate();
    assert!(
        try_publish(
            &state,
            &tenant,
            &stranger,
            9000,
            &[&["h", &h], &["p", &person_hex]]
        )
        .await
        .is_err(),
        "a non-member wrote a no-op kind:9000 into the group"
    );
    // The owner adds a person, one at a time or beside a refused agent.
    try_publish(
        &state,
        &tenant,
        &owner,
        9000,
        &[&["h", &h], &["p", &other_hex], &["p", &agent_hex]],
    )
    .await
    .expect("owner adds a person");

    let members: Vec<String> = group_state_tags(&state, &tenant, group, 39002)
        .await
        .into_iter()
        .filter(|tag| tag[0] == "p")
        .map(|tag| tag[1].clone())
        .collect();
    for (keys, expected) in [
        (&owner, true),
        (&person, true),
        (&other, true),
        (&agent, false),
    ] {
        assert_eq!(
            members.contains(&keys.public_key().to_hex()),
            expected,
            "{members:?}"
        );
    }
}

/// A fresh key that `owner` binds to `group`.
async fn bound_agent(state: &AppState, tenant: &TenantContext, group: Uuid, owner: &Keys) -> Keys {
    let agent = Keys::generate();
    let outcome = state
        .db
        .bind_agent_to_group(
            buzz_db::Scope::Home(tenant.community()),
            buzz_db::agent_binding::BindRequest {
                agent_pubkey: &agent.public_key().to_bytes(),
                group_channel_id: group,
                creator_pubkey: &owner.public_key().to_bytes(),
                request_event_id: &[7; 32],
                reference: None,
            },
            &state.relay_keypair,
        )
        .await
        .expect("bind");
    assert!(matches!(
        outcome,
        buzz_db::agent_binding::BindOutcome::Bound { .. }
    ));
    agent
}

/// A key bound to a group is an agent, so no kind:9000 may put it in a
/// group, as a guest or in any other role, including the group that owns it.
/// The relay and the roster write each refuse it.
/// Mutation: drop `group_bound` from `is_agent` and the
/// bound check in `put_members_on` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_bound_key_may_not_be_put_in_a_group() {
    let state = state().await;
    let tenant = community(&state, "groups-bound-agent").await;
    let owner = Keys::generate();
    let group = make_group(&state, &tenant, &owner, &[]).await;
    let agent = bound_agent(&state, &tenant, group, &owner).await;
    let (h, agent_hex) = (group.to_string(), agent.public_key().to_hex());

    for p_tag in [
        vec!["p", &agent_hex, "guest"],
        vec!["p", &agent_hex, "member"],
        vec!["p", &agent_hex, "admin"],
        vec!["p", &agent_hex],
    ] {
        refused_with(
            try_publish(&state, &tenant, &owner, 9000, &[&["h", &h], &p_tag]).await,
            GROUP_PEOPLE_ONLY,
        );
    }
    let roster = group_state_tags(&state, &tenant, group, 39002).await;
    assert!(
        !roster
            .iter()
            .any(|tag| tag[0] == "p" && tag[1] == agent_hex),
        "{roster:?}"
    );
}

/// No group create may name a bound key as creator or member.
/// Mutation: drop `group_bound` from `is_agent` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_bound_key_may_not_found_a_group() {
    let state = state().await;
    let tenant = community(&state, "groups-bound-founder").await;
    let owner = Keys::generate();
    let group = make_group(&state, &tenant, &owner, &[]).await;
    let agent = bound_agent(&state, &tenant, group, &owner).await;
    let agent_hex = agent.public_key().to_hex();

    refused_with(
        try_create_group(&state, &tenant, &agent, &[]).await.1,
        GROUP_PEOPLE_ONLY,
    );
    refused_with(
        try_create_group(&state, &tenant, &owner, &[&["p", &agent_hex]])
            .await
            .1,
        GROUP_PEOPLE_ONLY,
    );
}

/// A bound key that presents a NIP-OA `auth` tag is refused as
/// `agent_key_group_bound` (403), not as an owner-link outage, on HTTP and on
/// socket AUTH, and keeps no personal owner.
/// Mutation: drop the `AgentKeyGroupBound` arm in `write_agent_owner` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_bound_key_with_an_auth_tag_is_refused_as_group_bound() {
    use crate::api::relay_members::{enforce_relay_membership, MembershipRefusal};
    let state = state().await;
    let tenant = community(&state, "groups-bound-auth-tag").await;
    let owner = Keys::generate();
    let group = make_group(&state, &tenant, &owner, &[]).await;
    let agent = bound_agent(&state, &tenant, group, &owner).await;
    let tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").expect("tag");
    let signed_at = nostr::Timestamp::now().as_secs();

    let refusal = enforce_relay_membership(
        &state,
        &tenant,
        &agent.public_key().to_bytes(),
        Some(&tag),
        Some(signed_at),
        None,
    )
    .await
    .expect_err("a bound key takes no personal owner");
    let MembershipRefusal::Api(reason, (status, body)) = refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(reason, crate::access::AuthReason::Restricted);
    assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
    assert_eq!(body.0, json!({ "error": "agent_key_group_bound" }));

    let link = crate::api::relay_members::link_agent_owner(
        &state,
        &tenant,
        &agent.public_key(),
        &owner.public_key(),
    )
    .await;
    let denial = crate::handlers::auth::owner_link_denial(link, false).expect("refused");
    assert_eq!(denial.reason, "restricted: agent_key_group_bound");
    assert_eq!(denial.class, buzz_auth::DenialClass::AuthorizationDenied);

    let stored = state
        .db
        .get_agent_channel_policy(
            buzz_db::Scope::Home(tenant.community()),
            &agent.public_key().to_bytes(),
        )
        .await
        .expect("read owner");
    assert!(
        stored.and_then(|(_, owner)| owner).is_none(),
        "owner recorded"
    );
}

/// Anyone in the community reads a group by naming it or with
/// `#t:["group"]`; ordinary reads and the system-channel opt-in leave it
/// out.
/// Mutation: drop `groups` from `filter_channel_scope` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn groups_are_read_by_name_or_by_the_group_opt_in() {
    let state = state().await;
    let tenant = community(&state, "groups-reads").await;
    let (creator, stranger) = (Keys::generate(), Keys::generate());
    let group = make_group(&state, &tenant, &creator, &[]).await;
    let stream = create_channel(&state, &tenant, &creator, &[]).await;
    let group_metadata = metadata_event_id(&state, &tenant, group).await;
    let stream_metadata = metadata_event_id(&state, &tenant, stream).await;
    let me = stranger.public_key().to_hex();
    let creator_hex = creator.public_key().to_hex();

    for (filter, sees_group) in [
        (json!({"kinds": [39000]}), false),
        (json!({"kinds": [39000], "#t": ["system"]}), false),
        (json!({"kinds": [39000], "#P": [creator_hex]}), false),
        (json!({"kinds": [39000], "#t": ["group"]}), true),
        (json!({"kinds": [39000], "#d": [group.to_string()]}), true),
    ] {
        let ids = req_event_ids(&state, &tenant, &stranger, filter.clone()).await;
        assert_eq!(
            ids.contains(&group_metadata),
            sees_group,
            "{filter}: {ids:?}"
        );
        if filter.get("#d").is_none() && filter.get("#t") != Some(&json!(["group"])) {
            // Ordinary reads still see the stream.
            let sees_stream = filter.get("#t").is_none() || filter.get("#P").is_some();
            assert_eq!(
                ids.contains(&stream_metadata),
                sees_stream,
                "{filter}: {ids:?}"
            );
        }
    }

    // The creator finds the groups they belong to.
    let mine = req_event_ids(
        &state,
        &tenant,
        &creator,
        json!({"kinds": [39002], "#p": [creator_hex], "#t": ["group"]}),
    )
    .await;
    assert_eq!(mine.len(), 1, "{mine:?}");
    let not_member = req_event_ids(
        &state,
        &tenant,
        &stranger,
        json!({"kinds": [39002], "#p": [me], "#t": ["group"]}),
    )
    .await;
    assert!(not_member.is_empty(), "{not_member:?}");
}

/// A group is a list, not a chat: its owner cannot post, react, comment,
/// open a forum thread, draw on a canvas or start a huddle in it, while the
/// same post in a stream goes through and the group still takes the kinds
/// that manage it (an edit and an add).
/// Mutation: drop the `takes_kind` check from ingest, or add
/// `KIND_STREAM_MESSAGE` to `takes_kind` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_takes_no_posts() {
    let state = state().await;
    let tenant = community(&state, "groups-no-posts").await;
    let owner = Keys::generate();
    let group = make_group(&state, &tenant, &owner, &[]).await;
    let h = group.to_string();
    // The group's own edit is something a reaction or comment could target.
    let edit = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", h.as_str()]).expect("tag"),
            Tag::parse(["about", "Reviewers"]).expect("tag"),
        ])
        .sign_with_keys(&owner)
        .expect("sign");
    let target = edit.id.to_hex();
    match ingest_event(&state, &tenant, edit, http_auth(&owner)).await {
        Ok(result) => assert!(result.accepted, "{}", result.message),
        Err(error) => panic!("edit the group: {error:?}"),
    }

    // A reaction takes its channel from its target, so its refusal is the
    // reaction's own not-found denial rather than one naming the group.
    for (kind, extra, reason) in [
        (9, None, GROUP_TAKES_NO_POSTS),
        (
            7,
            Some(["e", target.as_str()]),
            "reaction target event not found",
        ),
        (45001, None, GROUP_TAKES_NO_POSTS),
        (45003, Some(["e", target.as_str()]), GROUP_TAKES_NO_POSTS),
        (40100, None, GROUP_TAKES_NO_POSTS),
        (48101, None, GROUP_TAKES_NO_POSTS),
    ] {
        let h_tag = ["h", h.as_str()];
        let mut tags: Vec<&[&str]> = vec![&h_tag];
        if let Some(tag) = &extra {
            tags.push(tag);
        }
        refused_with(
            try_publish(&state, &tenant, &owner, kind, &tags).await,
            reason,
        );
    }

    let stream = create_channel(&state, &tenant, &owner, &[])
        .await
        .to_string();
    try_publish(&state, &tenant, &owner, 9, &[&["h", stream.as_str()]])
        .await
        .expect("a stream takes posts");

    let person = Keys::generate().public_key().to_hex();
    try_publish(
        &state,
        &tenant,
        &owner,
        9000,
        &[&["h", h.as_str()], &["p", person.as_str()]],
    )
    .await
    .expect("a group still takes adds");
}

/// Two groups never share a name, ignoring case, at create or by rename.
/// Both are client refusals from ingest, not internal errors. A group may
/// share a stream's name, whichever came first, since a group is mentioned
/// with `@` and a channel with `#`.
/// Mutation: drop migration 0122's index, or the `GROUP_NAME_INDEX` arm of
/// `listed_name_taken`, or the `GroupNameTaken` arms in ingest → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn group_names_are_unique_among_groups() {
    let state = state().await;
    let tenant = community(&state, "groups-names").await;
    let owner = Keys::generate();
    let name = format!("Reviewers-{}", Uuid::new_v4().simple());

    try_make_group(&state, &tenant, &owner, &name, &[])
        .await
        .expect("create the first group");
    for taken in [name.to_lowercase(), name.to_uppercase()] {
        let refused = try_make_group(&state, &tenant, &owner, &taken, &[])
            .await
            .expect_err("a second group with the name");
        assert!(
            refused.contains(&format!(
                "Rejected(\"invalid: a group named \\\"{taken}\\\""
            )),
            "{refused}"
        );
    }

    let other = make_group(&state, &tenant, &owner, &[]).await;
    let renamed = name.to_uppercase();
    let refused = edit_channel(
        &state,
        &tenant,
        &owner,
        other,
        &[&["name", renamed.as_str()]],
    )
    .await
    .expect_err("rename to a taken group name");
    // A client refusal, not an internal error that happens to name the group.
    assert!(
        refused.contains("Rejected(\"invalid: a group named") && refused.contains(&renamed),
        "{refused}"
    );

    let stream = Uuid::new_v4().to_string();
    try_publish(
        &state,
        &tenant,
        &owner,
        9007,
        &[&["h", stream.as_str()], &["name", name.as_str()]],
    )
    .await
    .expect("a stream may share a group's name");
    let stream_name = format!("Stream-{}", Uuid::new_v4().simple());
    let stream = Uuid::new_v4().to_string();
    try_publish(
        &state,
        &tenant,
        &owner,
        9007,
        &[&["h", stream.as_str()], &["name", stream_name.as_str()]],
    )
    .await
    .expect("create a stream");
    try_make_group(&state, &tenant, &owner, &stream_name, &[])
        .await
        .expect("a group may share a stream's name");
}

/// Anyone can create a group with a kind:9007 and becomes its owner. The
/// create is stored, the channel row is a group, the creator is its only
/// owner (kind:39001), and a person the create names starts as a member
/// (kind:39002).
/// Mutation: refuse `channel_type=group` on kind:9007, or seat the creator
/// with another role → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn anyone_creates_a_group_and_owns_it() {
    let state = state().await;
    let tenant = community(&state, "groups-create").await;
    let (creator, person) = (Keys::generate(), Keys::generate());
    let (creator_hex, person_hex) = (creator.public_key().to_hex(), person.public_key().to_hex());

    let (group, created) =
        try_create_group(&state, &tenant, &creator, &[&["p", person_hex.as_str()]]).await;
    created.expect("anyone can create a group");

    let channel = state
        .db
        .get_channel(buzz_db::Scope::Channel(tenant.community(), group))
        .await
        .expect("the group's channel row");
    assert_eq!(channel.channel_type, "group");
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND kind = 9007")
            .bind(tenant.community().as_uuid())
            .fetch_one(state.db.pool())
            .await
            .expect("count creates");
    assert_eq!(stored, 1, "the create is stored");

    let tagged = |tags: Vec<Vec<String>>| -> Vec<Vec<String>> {
        tags.into_iter().filter(|tag| tag[0] == "p").collect()
    };
    assert_eq!(
        tagged(group_state_tags(&state, &tenant, group, 39001).await),
        [vec![
            "p".to_string(),
            creator_hex.clone(),
            "owner".to_string()
        ]],
    );
    let mut members: Vec<String> = tagged(group_state_tags(&state, &tenant, group, 39002).await)
        .into_iter()
        .map(|tag| tag[1].clone())
        .collect();
    members.sort();
    let mut expected = vec![creator_hex, person_hex];
    expected.sort();
    assert_eq!(members, expected);
}

/// With `BUZZ_GROUPS_ENABLED=false`, a valid kind:9007 for a group is refused
/// with the creation-off reason and writes nothing: no channel row and no
/// stored create, even when it asks for `admin_adds` or names a person. A
/// create the shape checks refuse keeps its own reason. A group created
/// before keeps every rule: it takes no posts, stays open, holds only people,
/// and its admins still add people and edit it. A stream create still works,
/// and NIP-11 leaves out `buzz-groups`.
/// Mutation: drop the `groups_enabled` check from ingest, or from
/// `nip11_document` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn group_creation_off_refuses_creates_and_keeps_existing_groups_rules() {
    let on = state().await;
    let tenant = community(&on, "groups-creation-off").await;
    let (owner, agent) = person_and_agent(&on, &tenant).await;
    let person = Keys::generate();
    let (agent_hex, person_hex) = (agent.public_key().to_hex(), person.public_key().to_hex());
    let group = make_group(&on, &tenant, &owner, &[]).await;
    let h = group.to_string();

    let off = {
        let mut state = (*on).clone();
        let mut config = (*state.config).clone();
        config.groups_enabled = false;
        state.config = Arc::new(config);
        Arc::new(state)
    };
    let stored_creates = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM events WHERE community_id = $1 AND kind = 9007",
        )
        .bind(tenant.community().as_uuid())
        .fetch_one(on.db.pool())
        .await
        .expect("count creates")
    };

    for extra in [
        &[][..],
        &[&["admin_adds", "true"][..]][..],
        &[&["p", person_hex.as_str()][..]][..],
    ] {
        let (id, created) = try_create_group(&off, &tenant, &owner, extra).await;
        refused_with(created, GROUP_CREATION_OFF);
        assert!(
            matches!(
                off.db
                    .get_channel(buzz_db::Scope::Channel(tenant.community(), id))
                    .await,
                Err(buzz_db::DbError::ChannelNotFound(_))
            ),
            "{extra:?} left a channel row"
        );
    }
    assert_eq!(stored_creates().await, 1, "a refused create was stored");
    refused_with(
        try_create_group(&off, &tenant, &owner, &[&["visibility", "private"]])
            .await
            .1,
        GROUP_MUST_BE_OPEN,
    );

    refused_with(
        try_publish(&off, &tenant, &owner, 9, &[&["h", &h]]).await,
        GROUP_TAKES_NO_POSTS,
    );
    refused_with(
        edit_channel(&off, &tenant, &owner, group, &[&["visibility", "private"]]).await,
        GROUP_MUST_BE_OPEN,
    );
    refused_with(
        try_publish(
            &off,
            &tenant,
            &owner,
            9000,
            &[&["h", &h], &["p", &agent_hex]],
        )
        .await,
        GROUP_PEOPLE_ONLY,
    );
    try_publish(
        &off,
        &tenant,
        &owner,
        9000,
        &[&["h", &h], &["p", &person_hex]],
    )
    .await
    .expect("an existing group still takes adds");
    edit_channel(&off, &tenant, &owner, group, &[&["about", "Reviewers"]])
        .await
        .expect("an existing group can still be edited");

    create_channel(&off, &tenant, &owner, &[]).await;
    assert_eq!(stored_creates().await, 2, "a stream create is stored");

    for (state, advertised) in [(&on, true), (&off, false)] {
        let document = serde_json::to_value(
            crate::nip11::nip11_document(state, tenant.host())
                .await
                .expect("NIP-11 document"),
        )
        .expect("serialize NIP-11");
        let extensions = document["supported_extensions"]
            .as_array()
            .expect("supported_extensions");
        assert_eq!(
            extensions.contains(&json!("buzz-groups")),
            advertised,
            "{extensions:?}"
        );
    }
}

/// A group takes no workflow: a kind:30620 definition naming a group as its
/// channel is refused with the takes-no-posts reason, and the workflow is
/// not stored, while the same definition in a stream is. Ingest sends a
/// kind:30620 to the command executor before its own group gate, so
/// `handle_workflow_def` is the only check it meets, and this test drives the
/// command executor directly.
/// Mutation: drop the group check from `handle_workflow_def` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_workflow_definition_is_refused_in_a_group() {
    let state = state().await;
    let tenant = community(&state, "groups-workflow-def").await;
    let owner = Keys::generate();
    let group = make_group(&state, &tenant, &owner, &[]).await;
    let stream = create_channel(&state, &tenant, &owner, &[]).await;

    let define = |channel: Uuid| {
        let workflow_id = Uuid::new_v4();
        let event = EventBuilder::new(
            Kind::Custom(30620),
            "name: group-bot\ntrigger:\n  on: message_posted\nsteps:\n  - id: send\n    action: send_message\n    text: hello\n",
        )
        .tags([
            Tag::parse(["d", workflow_id.to_string().as_str()]).expect("tag"),
            Tag::parse(["h", channel.to_string().as_str()]).expect("tag"),
            Tag::parse(["name", "group-bot"]).expect("tag"),
        ])
        .sign_with_keys(&owner)
        .expect("sign");
        (workflow_id, event)
    };
    let (workflow_id, event) = define(group);
    match super::command_executor::handle_command(&tenant, &state, event, http_auth(&owner)).await {
        Err(crate::handlers::ingest::IngestError::Rejected(message)) => {
            assert_eq!(message, format!("invalid: {GROUP_TAKES_NO_POSTS}"));
        }
        Ok(result) => panic!("a workflow definition in a group: {}", result.message),
        Err(error) => panic!("a workflow definition in a group: {error:?}"),
    }
    assert!(
        state
            .db
            .get_workflow(buzz_db::Scope::Community(tenant.community()), workflow_id)
            .await
            .is_err(),
        "the refused definition was saved"
    );
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND kind = 30620")
            .bind(tenant.community().as_uuid())
            .fetch_one(state.db.pool())
            .await
            .expect("count definitions");
    assert_eq!(stored, 0, "the refused definition event was stored");

    let (workflow_id, event) = define(stream);
    super::command_executor::handle_command(&tenant, &state, event, http_auth(&owner))
        .await
        .expect("a stream takes a workflow definition");
    state
        .db
        .get_workflow(buzz_db::Scope::Community(tenant.community()), workflow_id)
        .await
        .expect("the stream's workflow is saved");
}

/// A workflow's `send_message` into a group is refused with the takes-no-posts
/// reason and stores no message, while the same step in a stream posts.
/// A workflow saved before the group existed could still run, so the sink
/// refuses it too.
/// Mutation: drop the group check from `RelayActionSink::send_message` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_workflow_send_message_is_refused_in_a_group() {
    use buzz_workflow::action_sink::{ActionSink, ActionSinkError};

    let state = state().await;
    let tenant = community(&state, "groups-workflow-send").await;
    let owner = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let group = make_group(&state, &tenant, &owner, &[]).await;
    let stream = create_channel(&state, &tenant, &owner, &[]).await;
    let sink = crate::workflow_sink::RelayActionSink::new(&state);
    let send = |channel: Uuid| {
        sink.send_message(
            tenant.community(),
            &channel.to_string(),
            "hello",
            "hello",
            true,
            &owner_hex,
            None,
        )
    };

    match send(group).await {
        Err(ActionSinkError::InvalidInput(message)) => {
            assert_eq!(message, GROUP_TAKES_NO_POSTS);
        }
        other => panic!("a workflow message into a group: {other:?}"),
    }
    let posted = |channel: Uuid| {
        let (state, tenant) = (&state, &tenant);
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM events \
                 WHERE community_id = $1 AND channel_id = $2 AND kind = 9",
            )
            .bind(tenant.community().as_uuid())
            .bind(channel)
            .fetch_one(state.db.pool())
            .await
            .expect("count messages")
        }
    };
    assert_eq!(posted(group).await, 0, "the refused message was stored");

    send(stream)
        .await
        .expect("a workflow message into a stream");
    assert_eq!(posted(stream).await, 1);
}

/// A group is open and its current members are already public in its
/// kind:39002, so it keeps no kind:40099 join, removal or leave notices:
/// adding, removing and leaving, by kind:9000, 9001 and 9022, store none, and
/// neither do a create's initial members, while the same steps in a stream
/// store them. The group's `channel_created` notice is unchanged.
/// Mutation: drop the `group` skip from `emit_member_notice`, or make
/// `persist_put_user`, `persist_remove_user`, `handle_leave_request` or
/// `handle_create_group` pass `false` for it → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_stores_no_member_notices() {
    let state = state().await;
    let tenant = community(&state, "groups-member-notices").await;
    let owner = Keys::generate();
    let (added, leaver) = (Keys::generate(), Keys::generate());
    let (added_hex, leaver_hex) = (added.public_key().to_hex(), leaver.public_key().to_hex());
    let group = make_group(&state, &tenant, &owner, &[]).await;
    let stream = create_channel(&state, &tenant, &owner, &[]).await;

    // The notice types stored in `channel`, sorted: the notices of one second
    // have no stored order.
    let notices = |channel: Uuid| {
        let (state, tenant) = (&state, &tenant);
        async move {
            let contents: Vec<String> = sqlx::query_scalar(
                "SELECT content FROM events \
                 WHERE community_id = $1 AND channel_id = $2 AND kind = 40099",
            )
            .bind(tenant.community().as_uuid())
            .bind(channel)
            .fetch_all(state.db.pool())
            .await
            .expect("read notices");
            let mut types: Vec<String> = contents
                .iter()
                .map(|content| {
                    serde_json::from_str::<serde_json::Value>(content).expect("notice JSON")["type"]
                        .as_str()
                        .expect("notice type")
                        .to_owned()
                })
                .collect();
            types.sort();
            types
        }
    };
    for channel in [group, stream] {
        let h = channel.to_string();
        try_publish(
            &state,
            &tenant,
            &owner,
            9000,
            &[&["h", &h], &["p", &added_hex], &["p", &leaver_hex]],
        )
        .await
        .expect("add people");
        try_publish(
            &state,
            &tenant,
            &owner,
            9001,
            &[&["h", &h], &["p", &added_hex]],
        )
        .await
        .expect("remove a person");
        try_publish(&state, &tenant, &leaver, 9022, &[&["h", &h]])
            .await
            .expect("leave");
    }

    assert_eq!(notices(group).await, ["channel_created"]);
    assert_eq!(
        notices(stream).await,
        [
            "channel_created",
            "member_joined",
            "member_joined",
            "member_left",
            "member_removed",
        ]
    );
    // A create's initial members: ingest adds them with the channel, then
    // the create's side effects announce them.
    let founder = Keys::generate();
    let founded = make_group(&state, &tenant, &owner, &[&founder]).await;
    assert_eq!(notices(founded).await, ["channel_created"]);
    let founder_hex = founder.public_key().to_hex();
    let founded_stream =
        create_channel(&state, &tenant, &owner, &[&["p", founder_hex.as_str()]]).await;
    assert_eq!(
        notices(founded_stream).await,
        ["channel_created", "member_joined"]
    );

    // The roster itself still changed.
    let members: Vec<String> = group_state_tags(&state, &tenant, group, 39002)
        .await
        .into_iter()
        .filter(|tag| tag[0] == "p")
        .map(|tag| tag[1].clone())
        .collect();
    assert_eq!(members, [owner.public_key().to_hex()]);
}
