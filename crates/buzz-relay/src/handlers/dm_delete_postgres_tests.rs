//! Postgres-backed tests for who may delete a DM (kind:9008).
//!
//! Every DM participant holds the role `member`, so the owner-only rule of
//! kind:9008 left nobody able to delete a DM. The DM's creator may, while
//! they are still in it.

use buzz_core::TenantContext;
use buzz_db::Scope;
use nostr::Keys;
use uuid::Uuid;

use super::dm_growth_postgres_tests::{hex, make_agent, members, open, rejected, set_of, submit};
use super::group_state_postgres_tests::{community, state};
use crate::state::AppState;

fn h_tag(dm: Uuid) -> Vec<Vec<String>> {
    vec![vec!["h".into(), dm.to_string()]]
}

async fn is_deleted(state: &AppState, tenant: &TenantContext, dm: Uuid) -> bool {
    state
        .db
        .get_channel(Scope::Channel(tenant.community(), dm))
        .await
        .map_or(true, |channel| channel.deleted_at.is_some())
}

/// The creator of a DM can delete it.
/// Mutation: keep the owner-only rule → "only owner can delete group" → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_creator_can_delete_a_dm() {
    let state = state().await;
    let tenant = community(&state, "dm-delete").await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let dm = open(&state, &tenant, &a, &[&b]).await.expect("open");

    let deleted = submit(&state, &tenant, &a, 9008, h_tag(dm))
        .await
        .expect("delete");
    assert!(deleted.accepted, "{}", deleted.message);
    assert!(is_deleted(&state, &tenant, dm).await);
}

/// Another participant cannot delete the DM, and it lives on.
/// Mutation: allow every member → B's delete is accepted → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn another_participant_cannot_delete_a_dm() {
    let state = state().await;
    let tenant = community(&state, "dm-delete-other").await;
    let (a, b, outsider) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open(&state, &tenant, &a, &[&b]).await.expect("open");

    for actor in [&b, &outsider] {
        let refused = submit(&state, &tenant, actor, 9008, h_tag(dm))
            .await
            .map(|r| (r.accepted, r.message));
        assert!(
            !matches!(refused, Ok((true, _))),
            "{} deleted the DM: {refused:?}",
            hex(actor)
        );
    }
    rejected(
        submit(&state, &tenant, &b, 9008, h_tag(dm))
            .await
            .map(|r| (r.accepted, r.message)),
        "only the creator can delete a DM",
    );
    assert!(!is_deleted(&state, &tenant, dm).await);
    assert_eq!(members(&state, &tenant, dm).await, set_of(&[&a, &b]));
}

/// The creator of a DM of three leaves it; the other two stay, and neither
/// of them may delete it. The creator, now outside it, may not either.
/// Mutation: let the creator delete after leaving → A's delete is accepted →
/// RED; make the creator the owner → the leave is refused as last owner → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_creator_who_left_cannot_delete_the_dm() {
    let state = state().await;
    let tenant = community(&state, "dm-delete-left").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open(&state, &tenant, &a, &[&b, &c]).await.expect("open");

    let left = submit(&state, &tenant, &a, 9022, h_tag(dm))
        .await
        .expect("leave");
    assert!(left.accepted, "{}", left.message);
    assert_eq!(members(&state, &tenant, dm).await, set_of(&[&b, &c]));

    for actor in [&a, &b, &c] {
        let refused = submit(&state, &tenant, actor, 9008, h_tag(dm))
            .await
            .map(|r| (r.accepted, r.message));
        assert!(
            !matches!(refused, Ok((true, _))),
            "{} deleted the DM: {refused:?}",
            hex(actor)
        );
    }
    assert!(!is_deleted(&state, &tenant, dm).await);
    assert_eq!(members(&state, &tenant, dm).await, set_of(&[&b, &c]));
}

/// The human who owns an agent gets no right to delete a DM the agent
/// created, whether or not they are in it.
/// Guard: a DM has no owner-role member, so the agent-owner path must not be
/// reachable for it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agents_owner_cannot_delete_a_dm_the_agent_created() {
    let state = state().await;
    let tenant = community(&state, "dm-delete-agent-owner").await;
    let (a, human, agent) = (Keys::generate(), Keys::generate(), Keys::generate());
    make_agent(&state, &tenant, &agent, &human, "anyone").await;
    let with_owner = open(&state, &tenant, &agent, &[&a, &human])
        .await
        .expect("open with owner");
    let without_owner = open(&state, &tenant, &agent, &[&a]).await.expect("open");

    for dm in [with_owner, without_owner] {
        let refused = submit(&state, &tenant, &human, 9008, h_tag(dm))
            .await
            .map(|r| (r.accepted, r.message));
        assert!(
            !matches!(refused, Ok((true, _))),
            "the agent's owner deleted the DM: {refused:?}"
        );
        assert!(!is_deleted(&state, &tenant, dm).await);
    }
}

/// Deleting is the creator's alone: the creator still cannot rename or
/// archive the DM through kind:9002, as before.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_creator_still_cannot_edit_a_dm() {
    let state = state().await;
    let tenant = community(&state, "dm-delete-edit").await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let dm = open(&state, &tenant, &a, &[&b]).await.expect("open");

    for tag in [["name", "renamed"], ["archived", "true"]] {
        let mut tags = h_tag(dm);
        tags.push(tag.iter().map(|s| s.to_string()).collect());
        let refused = submit(&state, &tenant, &a, 9002, tags)
            .await
            .map(|r| (r.accepted, r.message));
        assert!(
            !matches!(refused, Ok((true, _))),
            "the creator edited the DM with {tag:?}: {refused:?}"
        );
    }
}
