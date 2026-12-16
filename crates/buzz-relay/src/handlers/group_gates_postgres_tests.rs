//! Postgres-backed tests for the ways into a group that are not posts: a
//! command kind with a stray `h`, an operator kick's notice, a kind:9021 or
//! a management kind with content, and a typing indicator or an edit whose
//! channel read missed while a group was being created; and where an
//! approval command is stored instead of its `h` channel.

use std::sync::Arc;

use buzz_core::TenantContext;
use buzz_outbox::Handler;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::json;
use uuid::Uuid;

use super::group_state_postgres_tests::{
    community, create_channel, http_auth, make_group, req_event_ids, state,
};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

/// Ingest a kind `kind` event that `keys` signs with `content` and `tags`;
/// `Ok` is its event ID, `Err` its refusal.
async fn publish(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    kind: u16,
    content: &str,
    tags: &[&[&str]],
) -> Result<String, String> {
    let tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).expect("tag"))
        .collect();
    let event = EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign");
    let id = event.id.to_hex();
    match ingest_event(state, tenant, event, http_auth(keys)).await {
        Ok(result) if result.accepted => Ok(id),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// A pending approval anyone may act on, in a workflow of `channel` or of
/// the community home; returns its token hash, the value a kind:46030 or
/// 46031 names in its `d` tag.
async fn pending_approval(
    state: &AppState,
    tenant: &TenantContext,
    owner: &Keys,
    channel: Option<Uuid>,
) -> String {
    use sha2::{Digest, Sha256};

    let scope = || buzz_db::Scope::Home(tenant.community());
    let owner_bytes = owner.public_key().to_bytes().to_vec();
    state
        .db
        .ensure_user(scope(), &owner_bytes)
        .await
        .expect("ensure owner");
    let workflow = state
        .db
        .create_workflow(
            channel.map_or_else(scope, |channel| {
                buzz_db::Scope::Channel(tenant.community(), channel)
            }),
            &owner_bytes,
            "approval-test",
            r#"{"trigger":{"on":"manual"},"steps":[]}"#,
            &[0; 32],
        )
        .await
        .expect("create workflow");
    let run = state
        .db
        .create_workflow_run(
            scope(),
            workflow,
            None,
            None,
            &buzz_db::workflow::RunCause::Schedule,
        )
        .await
        .expect("create run");
    let token = Uuid::new_v4().to_string();
    state
        .db
        .create_approval(
            scope(),
            buzz_db::workflow::CreateApprovalParams {
                token: &token,
                workflow_id: workflow,
                run_id: run,
                step_id: "gate",
                step_index: 0,
                approver_spec: "any",
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            },
        )
        .await
        .expect("create approval");
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// A command that acts on no channel is stored with none, whatever `h` it
/// carries, so a DM open, an approval grant or an approval deny tagged with
/// a group is not read back through the group's `#h`.
/// Mutation: persist any of the three with the channel from its `h` tag →
/// the group's `#h` read returns it → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_command_with_a_stray_h_is_not_stored_in_a_group() {
    let state = state().await;
    let tenant = community(&state, "group-stray-h").await;
    let (owner, member, peer) = (Keys::generate(), Keys::generate(), Keys::generate());
    let group = make_group(&state, &tenant, &owner, &[&member]).await;
    let h = group.to_string();
    let peer_hex = peer.public_key().to_hex();

    let open = publish(
        &state,
        &tenant,
        &member,
        41010,
        "",
        &[&["p", &peer_hex], &["h", &h]],
    )
    .await
    .expect("open a DM");
    let grant_hash = pending_approval(&state, &tenant, &owner, None).await;
    let grant = publish(
        &state,
        &tenant,
        &member,
        46030,
        "",
        &[&["d", &grant_hash], &["h", &h]],
    )
    .await
    .expect("grant an approval");
    let deny_hash = pending_approval(&state, &tenant, &owner, None).await;
    let deny = publish(
        &state,
        &tenant,
        &member,
        46031,
        "",
        &[&["d", &deny_hash], &["h", &h]],
    )
    .await
    .expect("deny an approval");

    let read = req_event_ids(
        &state,
        &tenant,
        &member,
        json!({"kinds": [41010, 46030, 46031], "#h": [h]}),
    )
    .await;
    for (name, id) in [("DM open", open), ("grant", grant), ("deny", deny)] {
        assert!(!read.contains(&id), "the {name} is stored in the group");
    }
}

/// An approval grant or deny is stored under its workflow's channel, so a
/// community member outside that private channel can't read the approver's
/// note with a kind-only query, whatever `h` the approval carries.
/// Mutation: persist either with `CommandChannel::Home` → the outsider's
/// kind-only read returns it → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_approval_stays_in_its_workflow_channel() {
    let state = state().await;
    let tenant = community(&state, "approval-channel").await;
    let (owner, outsider) = (Keys::generate(), Keys::generate());
    let private = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
    let stream = create_channel(&state, &tenant, &outsider, &[]).await;
    let (h_private, h_stream) = (private.to_string(), stream.to_string());

    let grant_hash = pending_approval(&state, &tenant, &owner, Some(private)).await;
    let grant = publish(
        &state,
        &tenant,
        &owner,
        46030,
        "ship it",
        &[&["d", &grant_hash], &["h", &h_private]],
    )
    .await
    .expect("grant an approval");
    let deny_hash = pending_approval(&state, &tenant, &owner, Some(private)).await;
    let deny = publish(
        &state,
        &tenant,
        &owner,
        46031,
        "not yet",
        &[&["d", &deny_hash], &["h", &h_stream]],
    )
    .await
    .expect("deny an approval");

    let outsider_read =
        req_event_ids(&state, &tenant, &outsider, json!({"kinds": [46030, 46031]})).await;
    for (name, id) in [("grant", grant), ("deny", deny)] {
        assert!(!outsider_read.contains(&id), "an outsider reads the {name}");
        let stored: Option<Uuid> =
            sqlx::query_scalar("SELECT channel_id FROM events WHERE community_id = $1 AND id = $2")
                .bind(tenant.community().as_uuid())
                .bind(hex::decode(&id).expect("event id hex"))
                .fetch_one(state.db.pool())
                .await
                .expect("read the stored event");
        assert_eq!(
            stored,
            Some(private),
            "the {name} is not in its workflow's channel"
        );
    }
}

/// The `type` of each kind:40099 stored in `channel`.
async fn notice_types(state: &AppState, tenant: &TenantContext, channel: Uuid) -> Vec<String> {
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

/// An operator's kick stores no `admin_kick` notice in a group, as a group
/// keeps no member notices, while the same kick in a stream stores one.
/// Mutation: emit the kick's notice with `emit_system_message`, or pass
/// `false` for `group` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_operator_kick_stores_no_notice_in_a_group() {
    let state = state().await;
    let tenant = community(&state, "group-kick-notice").await;
    let (owner, member) = (Keys::generate(), Keys::generate());
    let group = make_group(&state, &tenant, &owner, &[&member]).await;
    let stream = super::group_state_postgres_tests::create_channel(
        &state,
        &tenant,
        &owner,
        &[&["p", &member.public_key().to_hex()]],
    )
    .await;

    for channel in [group, stream] {
        let item = buzz_outbox::ClaimedItem {
            community: tenant.community(),
            channel_id: Some(channel),
            id: Uuid::new_v4(),
            kind: super::admin_outbox_worker::KIND.to_owned(),
            payload: json!({
                "action_id": Uuid::new_v4().to_string(),
                "task_type": "system_message",
                "community_id": tenant.community().as_uuid().to_string(),
                "channel_id": channel.to_string(),
                "target": member.public_key().to_hex(),
            }),
            attempt: 1,
            max_attempts: 5,
            created_at: chrono::Utc::now(),
            claim_id: Uuid::new_v4(),
        };
        assert_eq!(
            super::admin_outbox_worker::handler(&state)
                .handle(&item)
                .await,
            buzz_outbox::Outcome::Done
        );
    }

    assert!(
        !notice_types(&state, &tenant, group)
            .await
            .contains(&"admin_kick".to_owned()),
        "the kick is announced in the group"
    );
    assert!(
        notice_types(&state, &tenant, stream)
            .await
            .contains(&"admin_kick".to_owned()),
        "the kick is not announced in the stream"
    );
}

/// A group takes its management kinds only without content, and no join:
/// a member's kind:9021 (with content or without), a member's kind:9022
/// with content and an owner's kind:9000, 9001 or 9002 with content are
/// refused and stored nowhere, so none of them becomes a post in the open
/// group. The same events without content are taken. A member's join to a
/// stream with `admin_adds` on still succeeds.
/// Mutation: drop the content check from the group gate in ingest, or let a
/// member's kind:9021 into a group → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_takes_no_join_and_no_content() {
    let state = state().await;
    let tenant = community(&state, "group-no-content").await;
    let (owner, member, other) = (Keys::generate(), Keys::generate(), Keys::generate());
    let group = make_group(&state, &tenant, &owner, &[&member, &other]).await;
    let h = group.to_string();
    let other_hex = other.public_key().to_hex();

    let h_tag: &[&str] = &["h", &h];
    let p_tag: &[&str] = &["p", &other_hex];
    let about: &[&str] = &["about", "x"];
    let refused: [(&Keys, u16, &str, Vec<&[&str]>); 6] = [
        (&member, 9021, "", vec![h_tag]),
        (&member, 9021, "hello", vec![h_tag]),
        (&member, 9022, "hello", vec![h_tag]),
        (&owner, 9000, "hello", vec![h_tag, p_tag]),
        (&owner, 9001, "hello", vec![h_tag, p_tag]),
        (&owner, 9002, "hello", vec![h_tag, about]),
    ];
    let mut refused_ids = Vec::new();
    for (keys, kind, content, tags) in &refused {
        let event = EventBuilder::new(Kind::Custom(*kind), *content)
            .tags(
                tags.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .sign_with_keys(keys)
            .expect("sign");
        refused_ids.push(event.id.to_hex());
        let result = ingest_event(&state, &tenant, event, http_auth(keys)).await;
        assert!(
            !matches!(&result, Ok(result) if result.accepted),
            "a kind:{kind} with content {content:?} was taken"
        );
    }
    let stored = req_event_ids(
        &state,
        &tenant,
        &owner,
        json!({"kinds": [9000, 9001, 9002, 9021, 9022], "#h": [h]}),
    )
    .await;
    for id in &refused_ids {
        assert!(!stored.contains(id), "a refused event is stored");
    }

    // Without content, the same management events are taken.
    publish(
        &state,
        &tenant,
        &owner,
        9002,
        "",
        &[&["h", &h], &["about", "x"]],
    )
    .await
    .expect("an edit without content");
    publish(
        &state,
        &tenant,
        &owner,
        9001,
        "",
        &[&["h", &h], &["p", &other_hex]],
    )
    .await
    .expect("a removal without content");
    publish(&state, &tenant, &member, 9022, "", &[&["h", &h]])
        .await
        .expect("a leave without content");

    // A stream with `admin_adds` on still takes a member's join.
    let stream = super::group_state_postgres_tests::create_channel(
        &state,
        &tenant,
        &owner,
        &[&["admin_adds", "true"], &["p", &other_hex]],
    )
    .await;
    publish(
        &state,
        &tenant,
        &other,
        9021,
        "",
        &[&["h", &stream.to_string()]],
    )
    .await
    .expect("a member's join to a stream");
}

/// A typing indicator whose channel read missed is refused even when the
/// channel exists by the membership gate: a group created in between passes
/// its creator through the gate, which reads the row again, and the event
/// must not be published into the group. Here the group exists before the
/// call, and the read before the gate is given as the miss it would have
/// been.
/// Mutation: test only the stale read for a group in
/// `publish_channel_ephemeral_read` (publish on a miss) → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn typing_whose_channel_read_missed_is_refused() {
    let state = state().await;
    let tenant = community(&state, "group-typing-race").await;
    let owner = Keys::generate();
    let group = make_group(&state, &tenant, &owner, &[]).await;
    let typing = EventBuilder::new(Kind::Custom(20002), "")
        .tags([Tag::parse(["h", group.to_string().as_str()]).expect("tag")])
        .sign_with_keys(&owner)
        .expect("sign");

    let result = super::event::publish_channel_ephemeral_read(
        &state,
        &tenant,
        typing,
        group,
        &owner.public_key().to_bytes(),
        None,
    )
    .await;
    assert!(
        matches!(&result, Err(super::ingest::IngestError::Rejected(message)) if message == "invalid: channel not found"),
        "{result:?}"
    );
}

/// A kind:40003 skips the membership gate, so a channel still missing after
/// ingest's second read was never checked, and a group created after that
/// read would take the edit past the group gate. Such an edit is refused.
/// Here the target already exists under a channel with no row, an agent's
/// message its owner edits, so the edit validator, which reads no channel
/// row on this path, finds it exactly as it would find a new group's
/// kind:9007 in the race.
/// Mutation: drop the missing-channel refusal after the second read in
/// ingest → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_edit_whose_channel_is_missing_is_refused() {
    let state = state().await;
    let tenant = community(&state, "group-edit-race").await;
    let (owner, agent) = (Keys::generate(), Keys::generate());
    let home = buzz_db::Scope::Home(tenant.community());
    for keys in [&owner, &agent] {
        state
            .db
            .ensure_user(home.clone(), &keys.public_key().to_bytes())
            .await
            .expect("ensure user");
    }
    state
        .db
        .set_agent_owner(
            home,
            &agent.public_key().to_bytes(),
            &owner.public_key().to_bytes(),
        )
        .await
        .expect("record the agent's owner");
    let missing = Uuid::new_v4();
    let h = missing.to_string();
    let target = EventBuilder::new(Kind::Custom(9), "hello")
        .tags([Tag::parse(["h", h.as_str()]).expect("tag")])
        .sign_with_keys(&agent)
        .expect("sign");
    state
        .db
        .insert_event(
            buzz_db::Scope::Channel(tenant.community(), missing),
            &target,
        )
        .await
        .expect("store the target");

    let edit = publish(
        &state,
        &tenant,
        &owner,
        40003,
        "edited",
        &[&["h", &h], &["e", &target.id.to_hex()]],
    )
    .await;
    assert_eq!(
        edit,
        Err(r#"Rejected("invalid: channel not found")"#.to_owned())
    );
}
