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
    community, create_channel, edit_channel, group_state_tags, http_auth, metadata_event_id,
    req_event_ids, state,
};
use super::groups::{
    GROUP_ADMIN_ADDS_REQUIRED, GROUP_MUST_BE_LISTED, GROUP_MUST_BE_OPEN, GROUP_NEVER_EXPIRES,
    GROUP_PEOPLE_ONLY, GROUP_TAKES_NO_POSTS,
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
            .ensure_user(tenant.community(), keys.public_key().as_bytes())
            .await
            .expect("ensure user");
    }
    state
        .db
        .set_agent_owner(
            tenant.community(),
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

/// A group is created open and listed with `admin_adds` on, whatever the
/// create leaves out, and neither a create nor an edit can make it private
/// or unlisted, give it a `ttl`, or turn `admin_adds` off. Other edits still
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

    let (group, created) = try_create_group(&state, &tenant, &creator, &[]).await;
    created.expect("create group");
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
    let labeled = try_create_group(&state, &tenant, &creator, &[&["t", "group"]]).await;
    assert!(labeled.1.is_err(), "label `group` is reserved");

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
    let (group, created) = try_create_group(&state, &tenant, &owner, &[&["p", &person_hex]]).await;
    created.expect("create group with a person");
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
    let (group, created) = try_create_group(&state, &tenant, &creator, &[]).await;
    created.expect("create group");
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
    let (group, created) = try_create_group(&state, &tenant, &owner, &[]).await;
    created.expect("create group");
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
/// A group may share a stream's name, since a group is mentioned with `@`
/// and a channel with `#`.
/// Mutation: drop migration 0116's index, or the `GROUP_NAME_INDEX` arm of
/// `listed_name_taken`, or the `GroupNameTaken` arms in ingest → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn group_names_are_unique_among_groups() {
    let state = state().await;
    let tenant = community(&state, "groups-names").await;
    let owner = Keys::generate();
    let name = format!("Reviewers-{}", Uuid::new_v4().simple());
    let create = |name: String| {
        let (state, tenant, owner) = (&state, &tenant, &owner);
        async move {
            let id = Uuid::new_v4().to_string();
            try_publish(
                state,
                tenant,
                owner,
                9007,
                &[
                    &["h", id.as_str()],
                    &["name", name.as_str()],
                    &["channel_type", "group"],
                ],
            )
            .await
        }
    };

    let name_taken = |result: Result<(), String>, name: String| {
        let refused = result.expect_err("a second group with the name");
        assert!(
            refused.contains("a group named") && refused.contains(&name),
            "{refused}"
        );
    };
    create(name.clone()).await.expect("create the first group");
    name_taken(create(name.to_lowercase()).await, name.to_lowercase());

    let (other, created) = try_create_group(&state, &tenant, &owner, &[]).await;
    created.expect("create another group");
    name_taken(
        edit_channel(
            &state,
            &tenant,
            &owner,
            other,
            &[&["name", name.to_uppercase().as_str()]],
        )
        .await,
        name.to_uppercase(),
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
}
