//! Postgres-backed tests for a group's `handle` and `mentionable` settings
//! over the real ingest path: kind:9007 and kind:9002 set them, kind:39000
//! publishes them, handles stay unique among a community's groups, and the
//! relay's `mentionable_groups` switch gates turning `mentionable` on.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{
    community, create_channel, edit_channel, group_state_tags, http_auth, metadata_event_id,
    req_event_ids, state,
};
use crate::handlers::groups::MENTIONABLE_GROUPS_OFF;
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

/// `state` with the relay's `mentionable_groups` switch set to `on`.
fn with_switch(state: &Arc<AppState>, on: bool) -> Arc<AppState> {
    let mut state = (**state).clone();
    let mut config = (*state.config).clone();
    config.mentionable_groups = on;
    state.config = Arc::new(config);
    Arc::new(state)
}

/// Create a group named `name` with `extra` tags; its id, or the refusal.
async fn create_group(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    creator: &Keys,
    name: &str,
    extra: &[&[&str]],
) -> Result<Uuid, String> {
    let id = Uuid::new_v4();
    let mut tags = vec![
        Tag::parse(["h", &id.to_string()]).unwrap(),
        Tag::parse(["name", name]).unwrap(),
        Tag::parse(["channel_type", "group"]).unwrap(),
    ];
    for tag in extra {
        tags.push(Tag::parse(tag.iter().copied()).unwrap());
    }
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags(tags)
        .sign_with_keys(creator)
        .expect("sign 9007");
    match ingest_event(state, tenant, event, http_auth(creator)).await {
        Ok(result) if result.accepted => Ok(id),
        Ok(result) => Err(result.message),
        Err(crate::handlers::ingest::IngestError::Rejected(message)) => Err(message),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// The `handle` a channel's kind:39000 publishes.
async fn published_handle(state: &AppState, tenant: &TenantContext, id: Uuid) -> Option<String> {
    group_state_tags(state, tenant, id, 39000)
        .await
        .into_iter()
        .find(|tag| tag.len() == 2 && tag[0] == "handle")
        .map(|tag| tag[1].clone())
}

/// Whether a channel's kind:39000 carries the bare `mentionable` flag.
async fn published_mentionable(state: &AppState, tenant: &TenantContext, id: Uuid) -> bool {
    group_state_tags(state, tenant, id, 39000)
        .await
        .iter()
        .any(|tag| tag.len() == 1 && tag[0] == "mentionable")
}

async fn mentionable_among(state: &AppState, tenant: &TenantContext, ids: &[Uuid]) -> Vec<Uuid> {
    let mut found = state
        .db
        .mentionable_groups_among(buzz_db::Scope::Channels(tenant.community(), ids.to_vec()))
        .await
        .expect("mentionable groups");
    found.sort();
    found
}

/// Every group gets a handle: the default from its name, with the lowest
/// free suffix when another group holds it, or the one its kind:9007 names,
/// which is refused when taken, ignoring case. kind:39000 publishes it, and
/// only a group takes one.
/// Mutation: drop the default handle from ingest, the suffix search in
/// `default_group_handle`, the `GroupHandleTaken` mapping, or the handle from
/// `group_metadata_tags` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn every_group_gets_a_unique_handle() {
    let state = state().await;
    let tenant = community(&state, "group-handles").await;
    let owner = Keys::generate();

    let first = create_group(&state, &tenant, &owner, "Design Crew", &[])
        .await
        .expect("first group");
    assert_eq!(
        published_handle(&state, &tenant, first).await.as_deref(),
        Some("design-crew")
    );
    // Another name with the same default takes the next free suffix.
    let second = create_group(&state, &tenant, &owner, "design / crew", &[])
        .await
        .expect("second group");
    assert_eq!(
        published_handle(&state, &tenant, second).await.as_deref(),
        Some("design-crew-2")
    );
    // A name with no ASCII letter or digit still gets a handle.
    let emoji = create_group(&state, &tenant, &owner, "🎨", &[])
        .await
        .expect("emoji group");
    assert_eq!(
        published_handle(&state, &tenant, emoji).await.as_deref(),
        Some("group")
    );

    let named = create_group(&state, &tenant, &owner, "Ops", &[&["handle", "@On-Call"]])
        .await
        .expect("explicit handle");
    assert_eq!(
        published_handle(&state, &tenant, named).await.as_deref(),
        Some("on-call")
    );
    let taken = create_group(&state, &tenant, &owner, "Other", &[&["handle", "ON-CALL"]])
        .await
        .expect_err("a taken handle, ignoring case");
    assert!(
        taken.contains("invalid: a group with handle \"on-call\" already exists"),
        "{taken}"
    );
    // An edit to another group's handle is refused the same way.
    let refused = edit_channel(&state, &tenant, &owner, first, &[&["handle", "On-Call"]])
        .await
        .expect_err("a taken handle by kind:9002");
    assert!(
        refused.contains("invalid: a group with handle") && refused.contains("on-call"),
        "{refused}"
    );
    let bad = create_group(&state, &tenant, &owner, "Bad", &[&["handle", "on call"]])
        .await
        .expect_err("a malformed handle");
    assert!(bad.starts_with("invalid:"), "{bad}");

    // A stream takes neither setting and publishes neither.
    let refused = {
        let id = Uuid::new_v4();
        let event = EventBuilder::new(Kind::Custom(9007), "")
            .tags([
                Tag::parse(["h", &id.to_string()]).unwrap(),
                Tag::parse(["name", "a stream"]).unwrap(),
                Tag::parse(["handle", "stream"]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        match ingest_event(&state, &tenant, event, http_auth(&owner)).await {
            Ok(result) if result.accepted => panic!("a stream took a handle"),
            Ok(result) => result.message,
            Err(crate::handlers::ingest::IngestError::Rejected(message)) => message,
            Err(error) => format!("{error:?}"),
        }
    };
    assert!(
        refused.contains(buzz_db::channel::GROUP_SETTINGS_ONLY),
        "{refused}"
    );
    let stream = create_channel(&state, &tenant, &owner, &[]).await;
    assert_eq!(published_handle(&state, &tenant, stream).await, None);

    // The same handle in another community is fine.
    let elsewhere = community(&state, "group-handles-elsewhere").await;
    let other = create_group(&state, &elsewhere, &owner, "x", &[&["handle", "on-call"]])
        .await
        .expect("another community");
    assert_eq!(
        published_handle(&state, &elsewhere, other).await.as_deref(),
        Some("on-call")
    );
}

/// With the switch off the relay refuses to turn `mentionable` on, at
/// create and by kind:9002, while handles and turning it off still work.
/// With it on, only an owner or admin turns it on; kind:39000 publishes the
/// flag; and `mentionable_groups_among` returns the group until it is
/// archived or made unmentionable, never a stream.
/// Mutation: drop the switch check from `mention_settings`, `handle` or
/// `mentionable` from the privileged kind:9002 tags, the flag from
/// `group_metadata_tags`, or a predicate from `mentionable_groups_among`
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn mentionable_follows_the_switch_and_group_authority() {
    let base = state().await;
    let (off, on) = (with_switch(&base, false), with_switch(&base, true));
    let tenant = community(&base, "group-mentionable").await;
    let (owner, member) = (Keys::generate(), Keys::generate());

    let refused = create_group(&off, &tenant, &owner, "Early", &[&["mentionable", "true"]])
        .await
        .expect_err("mentionable at create with the switch off");
    assert!(refused.contains(MENTIONABLE_GROUPS_OFF), "{refused}");

    let group = create_group(&off, &tenant, &owner, "Team", &[&["mentionable", "false"]])
        .await
        .expect("an unmentionable group");
    let refused = edit_channel(&off, &tenant, &owner, group, &[&["mentionable", "true"]])
        .await
        .expect_err("mentionable by 9002 with the switch off");
    assert!(refused.contains(MENTIONABLE_GROUPS_OFF), "{refused}");
    edit_channel(&off, &tenant, &owner, group, &[&["handle", "team-x"]])
        .await
        .expect("a handle change with the switch off");
    assert_eq!(
        published_handle(&base, &tenant, group).await.as_deref(),
        Some("team-x")
    );
    assert!(!published_mentionable(&base, &tenant, group).await);

    // A member who is not an owner or admin may not change either setting.
    let add = EventBuilder::new(Kind::Custom(9000), "")
        .tags([
            Tag::parse(["h", &group.to_string()]).unwrap(),
            Tag::parse(["p", &member.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    assert!(
        ingest_event(&on, &tenant, add, http_auth(&owner))
            .await
            .expect("add member")
            .accepted
    );
    for tags in [
        &[&["mentionable", "true"][..]][..],
        &[&["handle", "mine"][..]][..],
    ] {
        let refused = edit_channel(&on, &tenant, &member, group, tags)
            .await
            .expect_err("a member's change");
        assert!(refused.contains("actor not authorized"), "{refused}");
    }

    edit_channel(&on, &tenant, &owner, group, &[&["mentionable", "true"]])
        .await
        .expect("owner turns mentionable on");
    assert!(published_mentionable(&on, &tenant, group).await);

    let created_on = create_group(&on, &tenant, &owner, "Live", &[&["mentionable", "true"]])
        .await
        .expect("mentionable at create with the switch on");
    assert!(published_mentionable(&on, &tenant, created_on).await);
    let stream = create_channel(&on, &tenant, &owner, &[]).await;
    let unmentionable = create_group(&on, &tenant, &owner, "Quiet", &[])
        .await
        .expect("a plain group");
    let missing = Uuid::new_v4();
    let mut expected = vec![group, created_on];
    expected.sort();
    assert_eq!(
        mentionable_among(
            &on,
            &tenant,
            &[group, created_on, stream, unmentionable, missing]
        )
        .await,
        expected
    );
    // The same ids from another community name nothing.
    let elsewhere = community(&base, "group-mentionable-elsewhere").await;
    assert!(mentionable_among(&on, &elsewhere, &[group, created_on])
        .await
        .is_empty());

    // A stranger finds mentionable groups, and only those, with
    // `#t:["mentionable"]` on the real read path.
    let stranger = Keys::generate();
    let found = req_event_ids(
        &on,
        &tenant,
        &stranger,
        serde_json::json!({"kinds": [39000], "#t": ["mentionable"]}),
    )
    .await;
    for (id, expected) in [
        (group, true),
        (created_on, true),
        (unmentionable, false),
        (stream, false),
    ] {
        let metadata = metadata_event_id(&on, &tenant, id).await;
        assert_eq!(found.contains(&metadata), expected, "{id}: {found:?}");
    }
    // The discovery tag follows `P`, so the labels (the `t`s between the
    // type and `P`) never include it. A client that echoes it back as a
    // label still edits the group, and the group publishes no such label.
    edit_channel(
        &on,
        &tenant,
        &owner,
        group,
        &[&["t", "design"], &["t", "mentionable"]],
    )
    .await
    .expect("labels echoed with the discovery tag");
    let identity: Vec<String> = group_state_tags(&on, &tenant, group, 39000)
        .await
        .into_iter()
        .filter(|tag| tag.len() == 2 && (tag[0] == "t" || tag[0] == "P"))
        .map(|tag| {
            if tag[0] == "P" {
                "P".to_owned()
            } else {
                tag[1].clone()
            }
        })
        .collect();
    assert_eq!(identity, ["group", "design", "P", "mentionable"]);
    let labels_of = |tags: Vec<Vec<String>>| -> Vec<String> {
        tags.into_iter()
            .skip_while(|tag| tag[0] != "t")
            .skip(1)
            .take_while(|tag| tag[0] != "P")
            .filter(|tag| tag[0] == "t")
            .map(|tag| tag[1].clone())
            .collect()
    };
    // A client that echoes a group's full eight labels plus the discovery
    // tag sends nine `t` values; the discovery value is dropped before the
    // labels are counted, so the edit is not refused as too many labels.
    let eight: Vec<String> = (1..=8).map(|i| format!("l{i}")).collect();
    let mut echoed: Vec<[&str; 2]> = eight.iter().map(|l| ["t", l.as_str()]).collect();
    echoed.push(["t", "mentionable"]);
    let echoed: Vec<&[&str]> = echoed.iter().map(|t| &t[..]).collect();
    edit_channel(&on, &tenant, &owner, group, &echoed)
        .await
        .expect("eight labels echoed with the discovery tag");
    assert_eq!(
        labels_of(group_state_tags(&on, &tenant, group, 39000).await),
        eight
    );
    // Echoed alone, the discovery tag clears a group's labels.
    edit_channel(&on, &tenant, &owner, group, &[&["t", "mentionable"]])
        .await
        .expect("labels cleared by echoing only the discovery tag");
    assert!(labels_of(group_state_tags(&on, &tenant, group, 39000).await).is_empty());
    assert!(published_mentionable(&on, &tenant, group).await);
    // A group created with its eight labels and the echoed discovery tag
    // keeps the eight.
    let mut create_tags: Vec<[&str; 2]> = eight.iter().map(|l| ["t", l.as_str()]).collect();
    create_tags.push(["t", "mentionable"]);
    let create_tags: Vec<&[&str]> = create_tags.iter().map(|t| &t[..]).collect();
    let echoed_at_create = create_group(&on, &tenant, &owner, "Echoed", &create_tags)
        .await
        .expect("a group created with its labels and the echoed discovery tag");
    assert_eq!(
        labels_of(group_state_tags(&on, &tenant, echoed_at_create, 39000).await),
        eight
    );
    // A stream keeps `mentionable` as an ordinary label.
    edit_channel(&on, &tenant, &owner, stream, &[&["t", "mentionable"]])
        .await
        .expect("a stream labelled mentionable");
    assert_eq!(
        labels_of(group_state_tags(&on, &tenant, stream, 39000).await),
        ["mentionable"]
    );

    // Turning it off works with the switch off; archiving drops it too.
    edit_channel(&off, &tenant, &owner, group, &[&["mentionable", "false"]])
        .await
        .expect("turning mentionable off with the switch off");
    assert!(!published_mentionable(&on, &tenant, group).await);
    on.db
        .archive_channel(buzz_db::Scope::Channel(tenant.community(), created_on))
        .await
        .expect("archive");
    assert!(mentionable_among(&on, &tenant, &[group, created_on])
        .await
        .is_empty());
}

/// A group stored before handles existed has none until its first settings
/// edit, which stores its default, with the lowest free suffix when another
/// group holds it, and publishes it. A rename later keeps the stored handle.
/// Mutation: drop the stored-default step from `update_channel_on` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_without_a_handle_gets_one_on_its_first_edit() {
    let state = with_switch(&state().await, true);
    let tenant = community(&state, "group-legacy-handle").await;
    let owner = Keys::generate();
    let holder = create_group(&state, &tenant, &owner, "Platform", &[])
        .await
        .expect("holder");
    let legacy = create_group(&state, &tenant, &owner, "platform!", &[&["handle", "temp"]])
        .await
        .expect("legacy");
    // Stand in for a group created before the handle column existed.
    sqlx::query("UPDATE channels SET handle = NULL WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(legacy)
        .execute(state.db.pool())
        .await
        .expect("clear handle");
    let stored = || async {
        state
            .db
            .get_channel(buzz_db::Scope::Channel(tenant.community(), legacy))
            .await
            .expect("legacy channel")
            .handle
    };
    assert_eq!(stored().await, None);
    // Archiving alone writes no settings and stores no handle.
    edit_channel(&state, &tenant, &owner, legacy, &[&["archived", "true"]])
        .await
        .expect("archive");
    edit_channel(&state, &tenant, &owner, legacy, &[&["archived", "false"]])
        .await
        .expect("unarchive");
    assert_eq!(stored().await, None);

    edit_channel(&state, &tenant, &owner, legacy, &[&["about", "hello"]])
        .await
        .expect("first edit");
    assert_eq!(stored().await.as_deref(), Some("platform-2"));
    assert_eq!(
        published_handle(&state, &tenant, legacy).await.as_deref(),
        Some("platform-2")
    );
    assert_eq!(
        published_handle(&state, &tenant, holder).await.as_deref(),
        Some("platform")
    );
    edit_channel(&state, &tenant, &owner, legacy, &[&["name", "Infra"]])
        .await
        .expect("rename");
    assert_eq!(stored().await.as_deref(), Some("platform-2"));
}

/// Run one historical REQ as `reader` holding a token limited to
/// `token_channels`; the IDs of the events sent before EOSE.
async fn scoped_req_event_ids(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    token_channels: Vec<Uuid>,
    filter: serde_json::Value,
) -> Vec<String> {
    let (conn, mut send_rx) =
        crate::handlers::group_state_postgres_tests::test_conn(tenant, reader);
    if let crate::connection::AuthState::Authenticated(auth) =
        &mut *conn.auth_state.lock().expect("auth state")
    {
        auth.channel_ids = Some(token_channels);
    }
    let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
    crate::handlers::req::handle_req("s".into(), vec![filter], vec![None], conn, state.clone())
        .await;
    let mut ids = Vec::new();
    while let Ok(frame) = send_rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("relay frame");
        match message[0].as_str() {
            Some("EVENT") => ids.push(message[2]["id"].as_str().expect("id").to_owned()),
            Some("EOSE") | Some("CLOSED") => return ids,
            other => panic!("unexpected frame {other:?}: {text}"),
        }
    }
    panic!("no EOSE; events so far: {ids:?}");
}

/// A token limited to some channels can still find a mentionable group to
/// mention, as it can look up a profile to `p` someone: it reads the
/// group's kind:39000 by `#t:["mentionable"]`, alone or with its `#d`. It reads
/// nothing else of the group (not its roster), and no group that is not
/// mentionable; with the switch off, nothing changes.
/// Mutation: drop `token_metadata_groups` from `filter_channel_scope`, or
/// its metadata-only check → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_scoped_token_finds_mentionable_groups_by_metadata_only() {
    let base = state().await;
    let (off, on) = (with_switch(&base, false), with_switch(&base, true));
    let tenant = community(&base, "group-scoped-token").await;
    let (owner, agent) = (Keys::generate(), Keys::generate());
    let channel = create_channel(&on, &tenant, &owner, &[]).await;
    let team = create_group(&on, &tenant, &owner, "Team", &[&["mentionable", "true"]])
        .await
        .expect("mentionable group");
    let quiet = create_group(&on, &tenant, &owner, "Quiet", &[])
        .await
        .expect("plain group");
    let (team_meta, quiet_meta) = (
        metadata_event_id(&on, &tenant, team).await,
        metadata_event_id(&on, &tenant, quiet).await,
    );
    let read = |state: &Arc<AppState>, filter: serde_json::Value| {
        let state = state.clone();
        let tenant = tenant.clone();
        let agent = agent.clone();
        async move { scoped_req_event_ids(&state, &tenant, &agent, vec![channel], filter).await }
    };

    let found = read(
        &on,
        serde_json::json!({"kinds": [39000], "#t": ["mentionable"]}),
    )
    .await;
    assert!(found.contains(&team_meta), "{found:?}");
    assert!(!found.contains(&quiet_meta), "{found:?}");
    let named = read(
        &on,
        serde_json::json!({
            "kinds": [39000],
            "#d": [team.to_string(), quiet.to_string()],
            "#t": ["mentionable"],
        }),
    )
    .await;
    assert!(named.contains(&team_meta), "{named:?}");
    assert!(!named.contains(&quiet_meta), "{named:?}");
    // A bare `#d` is not the way in: only `#t:["mentionable"]` binds the read
    // to a snapshot that still advertises the group.
    let bare = read(
        &on,
        serde_json::json!({"kinds": [39000], "#d": [team.to_string()]}),
    )
    .await;
    assert!(!bare.contains(&team_meta), "{bare:?}");
    // Its roster and any other kind stay closed, also beside kind:39000.
    for filter in [
        serde_json::json!({"kinds": [39002], "#d": [team.to_string()]}),
        serde_json::json!({"kinds": [39000, 39002], "#d": [team.to_string()]}),
        serde_json::json!({"kinds": [39000, 39002], "#t": ["mentionable"]}),
    ] {
        assert!(read(&on, filter.clone()).await.is_empty(), "{filter}");
    }
    // `#t:["group"]` is not the way in for a scoped token.
    let groups = read(&on, serde_json::json!({"kinds": [39000], "#t": ["group"]})).await;
    assert!(!groups.contains(&team_meta), "{groups:?}");
    let off_found = read(
        &off,
        serde_json::json!({"kinds": [39000], "#t": ["mentionable"]}),
    )
    .await;
    assert!(!off_found.contains(&team_meta), "{off_found:?}");

    // The group stops being advertised after the token's check passes: here
    // it is still stored as mentionable, but its current kind:39000 was
    // written without the flag (by a relay with group mentions off), as when
    // an owner turns `mentionable` off and edits `about` between the check
    // and the read. The scoped read returns nothing of it, even for a group
    // that kept a legacy `mentionable` label.
    sqlx::query("UPDATE channels SET labels = '{mentionable}' WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(team)
        .execute(base.db.pool())
        .await
        .expect("legacy label");
    edit_channel(
        &off,
        &tenant,
        &owner,
        team,
        &[&["about", "after the check"]],
    )
    .await
    .expect("an edit that publishes no flag");
    let after = metadata_event_id(&on, &tenant, team).await;
    for filter in [
        serde_json::json!({"kinds": [39000], "#t": ["mentionable"]}),
        serde_json::json!({"kinds": [39000], "#d": [team.to_string()], "#t": ["mentionable"]}),
    ] {
        let found = read(&on, filter.clone()).await;
        assert!(!found.contains(&after), "{filter}: {found:?}");
    }
}

/// kind:39000 says a group is mentionable only while the relay routes group
/// mentions: a group stored as mentionable is published without the flag and
/// its discovery tag by a relay with the switch off, and with them again
/// once it is back on.
/// Mutation: drop the switch mask from `emit_group_discovery_events` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn kind_39000_publishes_mentionable_only_while_the_switch_is_on() {
    let base = state().await;
    let (off, on) = (with_switch(&base, false), with_switch(&base, true));
    let tenant = community(&base, "group-mentionable-mask").await;
    let owner = Keys::generate();
    let group = create_group(&on, &tenant, &owner, "Masked", &[&["mentionable", "true"]])
        .await
        .expect("mentionable group");
    let discovery = |tags: &[Vec<String>]| {
        tags.iter()
            .any(|tag| tag.len() == 2 && tag[0] == "t" && tag[1] == "mentionable")
    };
    let tags = group_state_tags(&on, &tenant, group, 39000).await;
    assert!(published_mentionable(&on, &tenant, group).await && discovery(&tags));

    edit_channel(&off, &tenant, &owner, group, &[&["about", "switched off"]])
        .await
        .expect("edit with the switch off");
    let tags = group_state_tags(&on, &tenant, group, 39000).await;
    assert!(
        !published_mentionable(&on, &tenant, group).await,
        "{tags:?}"
    );
    assert!(!discovery(&tags), "{tags:?}");
    assert_eq!(
        published_handle(&on, &tenant, group).await.as_deref(),
        Some("masked")
    );

    edit_channel(&on, &tenant, &owner, group, &[&["about", "back on"]])
        .await
        .expect("edit with the switch on");
    let tags = group_state_tags(&on, &tenant, group, 39000).await;
    assert!(published_mentionable(&on, &tenant, group).await && discovery(&tags));

    // An archived group cannot be mentioned, so it is not published as
    // mentionable either.
    edit_channel(&on, &tenant, &owner, group, &[&["archived", "true"]])
        .await
        .expect("archive");
    let tags = group_state_tags(&on, &tenant, group, 39000).await;
    assert!(
        !published_mentionable(&on, &tenant, group).await,
        "{tags:?}"
    );
    assert!(!discovery(&tags), "{tags:?}");
}

/// The startup refresh brings a group's kind:39000 in line with the switch
/// after it changes: off drops the flag, on restores it. A handle spelled
/// `mentionable` is not the flag. Every group in the database is refreshed,
/// so this asserts on its own groups only.
/// Mutation: drop the comparison or the switch from
/// `reconcile_mentionable_group_flags`, match the flag by containment, or
/// publish through `emit_group_discovery_events` (which also rewrites the
/// roster events) instead of `emit_group_metadata_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_startup_refresh_follows_the_switch() {
    let base = state().await;
    let (off, on) = (with_switch(&base, false), with_switch(&base, true));
    let tenant = community(&base, "group-mentionable-refresh").await;
    let owner = Keys::generate();
    let group = create_group(&on, &tenant, &owner, "Refresh", &[&["mentionable", "true"]])
        .await
        .expect("mentionable group");
    // Not mentionable, but its handle is the word.
    let word = create_group(&on, &tenant, &owner, "Word", &[&["handle", "mentionable"]])
        .await
        .expect("handle group");
    let refresh = |state: &Arc<AppState>| {
        let state = state.clone();
        async move {
            crate::handlers::discovery_repair::reconcile_mentionable_group_flags(&state)
                .await
                .expect("refresh")
        }
    };
    let snapshot = |id: Uuid| {
        let on = on.clone();
        let tenant = tenant.clone();
        async move { metadata_event_id(&on, &tenant, id).await }
    };
    // The group's other discovery events (roster, admins): a refresh must
    // not rewrite them, only the kind:39000 that carries the flag.
    let others = |id: Uuid| {
        let on = on.clone();
        let tenant = tenant.clone();
        async move {
            let mut found: Vec<String> = on
                .db
                .query_events(
                    buzz_db::Scope::Community(tenant.community()),
                    &buzz_db::EventQuery {
                        kinds: Some(vec![39001, 39002, 39003]),
                        d_tag: Some(id.to_string()),
                        ..buzz_db::EventQuery::for_community(tenant.community())
                    },
                )
                .await
                .expect("query roster events")
                .into_iter()
                .map(|stored| stored.event.id.to_hex())
                .collect();
            found.sort();
            found
        }
    };
    let word_before = snapshot(word).await;
    let others_before = others(group).await;
    assert!(!others_before.is_empty(), "the group has roster events");
    assert!(published_mentionable(&on, &tenant, group).await);

    refresh(&off).await;
    assert!(!published_mentionable(&on, &tenant, group).await);
    assert_eq!(
        others(group).await,
        others_before,
        "the refresh rewrites kind:39000 only"
    );
    assert_eq!(
        snapshot(word).await,
        word_before,
        "the handle is not the flag"
    );

    refresh(&on).await;
    assert!(published_mentionable(&on, &tenant, group).await);
    let group_after = snapshot(group).await;
    refresh(&on).await;
    assert_eq!(snapshot(group).await, group_after, "already in line");
    assert_eq!(
        snapshot(word).await,
        word_before,
        "the handle is not the flag"
    );
}
