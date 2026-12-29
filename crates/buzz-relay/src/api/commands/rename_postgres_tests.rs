//! Postgres tests for the `channel_rename` command executor. Each test owns a
//! scratch database: the signer mode is deployment-wide.

use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{community, create_channel, group_state_tags};
use crate::handlers::operator_rename_postgres_tests::{
    grant_operator, scratch_state, set_signer_mode,
};
use buzz_db::operator_commands::{NewCommand, Step};

fn event(keys: &Keys, tags: &[&[&str]]) -> Event {
    EventBuilder::new(Kind::Custom(9002), "")
        .tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap()))
        .sign_with_keys(keys)
        .expect("sign 9002")
}

/// Propose as `a`, approve as `b`, and run the rename with `b`'s `event`.
async fn run(
    state: &std::sync::Arc<crate::state::AppState>,
    a: &Keys,
    b: &Keys,
    intent: &Value,
    event: &Event,
) -> Result<Value, (axum::http::StatusCode, axum::Json<Value>)> {
    let host = intent["community_host"].as_str().expect("host");
    let target = *state
        .db
        .lookup_community_by_host(buzz_db::Scope::Fleet, host)
        .await
        .expect("lookup")
        .expect("community")
        .id
        .as_uuid();
    let cp = state.db.control_plane();
    let id = Uuid::new_v4();
    let step = cp
        .propose_operator_command(NewCommand {
            id,
            kind: "channel_rename",
            intent,
            target_community: Some(target),
            proposed_by: &a.public_key().to_bytes(),
        })
        .await
        .expect("propose");
    assert!(matches!(step, Step::Pending(_)), "two signers wait");
    let Step::Execute(completion) = cp
        .approve_operator_command(id, &b.public_key().to_bytes())
        .await
        .expect("approve")
    else {
        panic!("the approval completes the quorum");
    };
    let (completion, receipt) =
        super::rename(state, completion, intent, Some(event), &b.public_key()).await?;
    completion.finish(&receipt).await.expect("finish");
    assert!(super::after_commit(state, &receipt).await, "published");
    Ok(receipt)
}

/// With two signers an approved command renames an archived listed channel
/// that no operator has authority over, keeps it archived and publishes the
/// new name. A wrong event or a stale expected name changes nothing.
/// Mutation: drop the expected-name check or the event checks → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_approved_command_renames_an_archived_listed_channel() {
    let (state, _scratch) = scratch_state("rename_command").await;
    let tenant = community(&state, "rename-command").await;
    let owner = Keys::generate();
    let (a, b) = (Keys::generate(), Keys::generate());
    grant_operator(&state, &a).await;
    grant_operator(&state, &b).await;
    set_signer_mode(&state, 2).await;
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let scope = || buzz_db::Scope::Channel(tenant.community(), channel);
    state.db.archive_channel(scope()).await.expect("archive");
    let old = state.db.get_channel(scope()).await.expect("channel").name;
    let h = channel.to_string();
    let intent = json!({
        "community_host": tenant.host(),
        "channel_id": channel,
        "expected_name": old,
        "new_name": "repaired",
    });

    for (keys, tags) in [
        (&a, &[&["h", h.as_str()][..], &["name", "repaired"][..]][..]),
        (&b, &[&["h", h.as_str()][..], &["name", "other"][..]][..]),
        (
            &b,
            &[
                &["h", h.as_str()][..],
                &["name", "repaired"][..],
                &["about", "x"][..],
            ][..],
        ),
    ] {
        let (status, _) = run(&state, &a, &b, &intent, &event(keys, tags))
            .await
            .expect_err("a wrong event is refused");
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    }
    let mut stale = intent.clone();
    stale["expected_name"] = json!("not-the-name");
    let rename = event(&b, &[&["h", &h], &["name", "repaired"]]);
    let (status, _) = run(&state, &a, &b, &stale, &rename)
        .await
        .expect_err("a stale expected name is refused");
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert_eq!(
        state.db.get_channel(scope()).await.expect("channel").name,
        old
    );

    let receipt = run(&state, &a, &b, &intent, &rename).await.expect("rename");
    assert_eq!(receipt["new_name"], "repaired");
    let renamed = state.db.get_channel(scope()).await.expect("channel");
    assert_eq!(renamed.name, "repaired");
    assert!(
        renamed.archived_at.is_some(),
        "the rename keeps it archived"
    );
    let tags = group_state_tags(&state, &tenant, channel, 39000).await;
    assert!(
        tags.iter()
            .any(|tag| tag.len() >= 2 && tag[0] == "name" && tag[1] == "repaired"),
        "{tags:?}"
    );
}

/// A rename whose discovery publication did not complete leaves the effect
/// outstanding; a replay of the command publishes the new name and clears it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_outstanding_publication_runs_on_replay() {
    let (state, _scratch) = scratch_state("rename_replay").await;
    let tenant = community(&state, "rename-replay").await;
    let owner = Keys::generate();
    let (a, b) = (Keys::generate(), Keys::generate());
    grant_operator(&state, &a).await;
    grant_operator(&state, &b).await;
    set_signer_mode(&state, 2).await;
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let scope = || buzz_db::Scope::Channel(tenant.community(), channel);
    let old = state.db.get_channel(scope()).await.expect("channel").name;
    let h = channel.to_string();
    let intent = json!({
        "community_host": tenant.host(),
        "channel_id": channel,
        "expected_name": old,
        "new_name": "republished",
    });
    let cp = state.db.control_plane();
    let id = Uuid::new_v4();
    cp.propose_operator_command(NewCommand {
        id,
        kind: "channel_rename",
        intent: &intent,
        target_community: Some(*tenant.community().as_uuid()),
        proposed_by: &a.public_key().to_bytes(),
    })
    .await
    .expect("propose");
    let Step::Execute(completion) = cp
        .approve_operator_command(id, &b.public_key().to_bytes())
        .await
        .expect("approve")
    else {
        panic!("the approval completes the quorum");
    };
    let rename = event(&b, &[&["h", &h], &["name", "republished"]]);
    let (completion, receipt) =
        super::rename(&state, completion, &intent, Some(&rename), &b.public_key())
            .await
            .expect("rename");
    // Commit with the publication owed, and never run it: a failed
    // publication leaves exactly this state.
    completion
        .finish_with_effects(&receipt, Some(&json!({ "effect": "publish_discovery" })))
        .await
        .expect("finish");
    let published = |tags: &[Vec<String>]| {
        tags.iter()
            .any(|tag| tag.len() >= 2 && tag[0] == "name" && tag[1] == "republished")
    };
    assert!(!published(
        &group_state_tags(&state, &tenant, channel, 39000).await
    ));

    let step = cp
        .approve_operator_command(id, &b.public_key().to_bytes())
        .await
        .expect("replay");
    let response = crate::api::commands::complete(
        &state,
        crate::api::commands::Kind::ChannelRename,
        step,
        None,
        &b.public_key(),
    )
    .await
    .expect("replay completes");
    assert!(response.0["effects_pending"].is_null(), "{}", response.0);
    assert!(published(
        &group_state_tags(&state, &tenant, channel, 39000).await
    ));
    let stored = cp.get_operator_command(id).await.unwrap().unwrap();
    assert!(stored.effects_pending.is_none());
}

/// A rename proposed while its community was served is refused when the
/// community is archived before the approval: execution requires the target
/// to still be served, not just to exist at the host.
/// Mutation: drop the serving predicate from `confirm_target_host` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_approval_after_the_community_is_archived_is_refused() {
    let (state, _scratch) = scratch_state("rename_archived_community").await;
    let owner = Keys::generate();
    let host = format!("rename-archived-{}.test", Uuid::new_v4().simple());
    let buzz_db::CreateCommunityWithOwnerResult::Created(created) = state
        .db
        .create_community_with_owner(
            buzz_db::Scope::Fleet,
            &host,
            &owner.public_key().to_hex(),
            &state.relay_keypair,
        )
        .await
        .expect("create community")
        .outcome
    else {
        panic!("community");
    };
    let tenant = buzz_core::TenantContext::resolved(created.id, &host);
    let (a, b) = (Keys::generate(), Keys::generate());
    grant_operator(&state, &a).await;
    grant_operator(&state, &b).await;
    set_signer_mode(&state, 2).await;
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let scope = || buzz_db::Scope::Channel(tenant.community(), channel);
    let old = state.db.get_channel(scope()).await.expect("channel").name;
    let intent = json!({
        "community_host": host,
        "channel_id": channel,
        "expected_name": old,
        "new_name": "renamed",
    });
    let cp = state.db.control_plane();
    let id = Uuid::new_v4();
    let step = cp
        .propose_operator_command(NewCommand {
            id,
            kind: "channel_rename",
            intent: &intent,
            target_community: Some(*created.id.as_uuid()),
            proposed_by: &a.public_key().to_bytes(),
        })
        .await
        .expect("propose");
    assert!(matches!(step, Step::Pending(_)), "two signers wait");
    state
        .db
        .archive_community_owned_by(
            buzz_db::Scope::Fleet,
            &host,
            &owner.public_key().to_hex(),
            &buzz_core::tenant::relay_url_authority(&state.config.relay_url),
        )
        .await
        .expect("archive community")
        .expect("owned community");

    let Step::Execute(completion) = cp
        .approve_operator_command(id, &b.public_key().to_bytes())
        .await
        .expect("approve")
    else {
        panic!("the approval completes the quorum");
    };
    let h = channel.to_string();
    let rename = event(&b, &[&["h", &h], &["name", "renamed"]]);
    let Err((status, body)) =
        super::rename(&state, completion, &intent, Some(&rename), &b.public_key()).await
    else {
        panic!("an archived community is refused");
    };
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(body.0["code"], "unknown_community_host", "{}", body.0);
    assert_eq!(
        state.db.get_channel(scope()).await.expect("channel").name,
        old
    );
}

/// The proposer retrying an executed rename after its community is archived
/// gets the saved receipt, even with the host still in this pod's cache; the
/// outstanding publication stays owed rather than reaching an archived host.
/// Mutation: validate the retried intent, or publish through the cache → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retry_after_the_community_is_archived_returns_the_receipt() {
    let (state, _scratch) = scratch_state("rename_retry_archived").await;
    let owner = Keys::generate();
    let host = format!("rename-retry-{}.test", Uuid::new_v4().simple());
    let buzz_db::CreateCommunityWithOwnerResult::Created(created) = state
        .db
        .create_community_with_owner(
            buzz_db::Scope::Fleet,
            &host,
            &owner.public_key().to_hex(),
            &state.relay_keypair,
        )
        .await
        .expect("create community")
        .outcome
    else {
        panic!("community");
    };
    let tenant = buzz_core::TenantContext::resolved(created.id, &host);
    let (a, b) = (Keys::generate(), Keys::generate());
    grant_operator(&state, &a).await;
    grant_operator(&state, &b).await;
    set_signer_mode(&state, 2).await;
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let scope = || buzz_db::Scope::Channel(tenant.community(), channel);
    let old = state.db.get_channel(scope()).await.expect("channel").name;
    let intent = json!({
        "community_host": host,
        "channel_id": channel,
        "expected_name": old,
        "new_name": "retried",
    });
    let cp = state.db.control_plane();
    let id = Uuid::new_v4();
    cp.propose_operator_command(NewCommand {
        id,
        kind: "channel_rename",
        intent: &intent,
        target_community: Some(*created.id.as_uuid()),
        proposed_by: &a.public_key().to_bytes(),
    })
    .await
    .expect("propose");
    let Step::Execute(completion) = cp
        .approve_operator_command(id, &b.public_key().to_bytes())
        .await
        .expect("approve")
    else {
        panic!("the approval completes the quorum");
    };
    let h = channel.to_string();
    let rename = event(&b, &[&["h", &h], &["name", "retried"]]);
    let (completion, receipt) =
        super::rename(&state, completion, &intent, Some(&rename), &b.public_key())
            .await
            .expect("rename");
    completion
        .finish_with_effects(&receipt, Some(&json!({ "effect": "publish_discovery" })))
        .await
        .expect("finish");
    crate::tenant::bind_community(state.as_ref(), &host)
        .await
        .expect("warm the host cache");
    state
        .db
        .archive_community_owned_by(
            buzz_db::Scope::Fleet,
            &host,
            &owner.public_key().to_hex(),
            &buzz_core::tenant::relay_url_authority(&state.config.relay_url),
        )
        .await
        .expect("archive community")
        .expect("owned community");

    let body =
        serde_json::to_vec(&json!({ "kind": "channel_rename", "intent": intent })).expect("body");
    let response = crate::api::commands::propose(&state, &a.public_key(), id, &body)
        .await
        .expect("the retry returns the receipt");
    assert_eq!(
        response.0["receipt"]["new_name"], "retried",
        "{}",
        response.0
    );
    assert!(!response.0["effects_pending"].is_null(), "{}", response.0);
    let stored = cp.get_operator_command(id).await.unwrap().unwrap();
    assert!(
        stored.effects_pending.is_some(),
        "the publication stays owed"
    );
}
