//! Postgres-backed tests for who may remove a membership request (NIP-MA)
//! through the real ingest path: its requester takes a pending one back with
//! a kind:5, nobody else removes it, and a decided request and its decision
//! are kept. Requests are stored directly, as the relay will store them.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, create_channel, state};
use super::membership_authority::{
    RequestRecordDeleter, PENDING_REQUEST_UNREMOVABLE, REQUEST_RECORD_UNDELETABLE,
    WITHDRAWAL_NOT_BY_REQUESTER,
};
use super::membership_authority_list_postgres_tests::{publish, sealed, Sealed};
use super::membership_authority_postgres_tests::{refused_with, with_flag};
use crate::state::AppState;

/// Store `event` in `channel` as the relay would have, without its handlers:
/// the event row and the mention rows its `p` tags make.
pub(super) async fn store(state: &AppState, tenant: &TenantContext, channel: Uuid, event: &Event) {
    state
        .db
        .insert_event(buzz_db::Scope::Channel(tenant.community(), channel), event)
        .await
        .expect("store event");
}

pub(super) fn signed(keys: &Keys, kind: u16, channel: Uuid, extra: &[&[&str]]) -> Event {
    let mut tags = vec![Tag::parse(["h", &channel.to_string()]).expect("h tag")];
    tags.extend(
        extra
            .iter()
            .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
    );
    EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign")
}

/// A pending request of `kind` by `requester` in `channel`: the event and its row.
pub(super) async fn plant_request(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
    requester: &Keys,
    kind: u16,
) -> Event {
    let request = signed(requester, kind, channel, &[]);
    store(state, tenant, channel, &request).await;
    sqlx::query(
        "INSERT INTO membership_authority_requests \
         (community_id, channel_id, request_id, pubkey, after_seq) VALUES ($1, $2, $3, $4, 0)",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(request.id.as_bytes().as_slice())
    .bind(requester.public_key().to_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("plant row");
    request
}

/// Settle `request` with a stored kind:9023 by the authority, which names
/// the request's author and `also`; returns it.
pub(super) async fn decide(
    state: &AppState,
    tenant: &TenantContext,
    sealed: &Sealed,
    request: &Event,
    also: &[&Keys],
) -> Event {
    let request_id = request.id.to_hex();
    // A join or leave names its author; a put or remove names the people it
    // asked about, which are `also`.
    let mut people = Vec::new();
    if matches!(request.kind.as_u16(), 9021 | 9022) {
        people.push(request.pubkey.to_hex());
    }
    people.extend(also.iter().map(|keys| keys.public_key().to_hex()));
    let mut tags: Vec<Vec<&str>> = vec![vec!["e", &request_id, "", "request"]];
    tags.extend(
        people
            .iter()
            .map(|key| vec!["p", key.as_str(), "", "declined"]),
    );
    let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
    let decision = signed(&sealed.authority, 9023, sealed.channel, &tags);
    store(state, tenant, sealed.channel, &decision).await;
    sqlx::query(
        "UPDATE membership_authority_requests SET decision_id = $3 \
         WHERE community_id = $1 AND request_id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(request.id.as_bytes().as_slice())
    .bind(decision.id.as_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("decide");
    decision
}

pub(super) async fn plant_owner(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
    owner: &Keys,
) {
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
         VALUES ($1, $2, $3, 'owner')",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(owner.public_key().to_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("plant owner");
}

pub(super) async fn live(state: &AppState, tenant: &TenantContext, event: &Event) -> bool {
    sqlx::query_scalar("SELECT deleted_at IS NULL FROM events WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(state.db.pool())
        .await
        .expect("liveness")
}

pub(super) async fn rows(state: &AppState, tenant: &TenantContext, channel: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM membership_authority_requests \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_one(state.db.pool())
    .await
    .expect("rows")
}

/// A kind:5 by `signer` for `target`.
async fn delete(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    signer: &Keys,
    target: &Event,
) -> Result<(), String> {
    let deletion = EventBuilder::new(Kind::Custom(5), "")
        .tags([Tag::event(target.id)])
        .sign_with_keys(signer)
        .expect("sign deletion");
    publish(state, tenant, signer, deletion).await
}

/// A kind:9005 by `signer` for `target` in `channel`.
async fn redact(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    signer: &Keys,
    channel: Uuid,
    target: &Event,
) -> Result<(), String> {
    publish(
        state,
        tenant,
        signer,
        signed(signer, 9005, channel, &[&["e", &target.id.to_hex()]]),
    )
    .await
}

/// A requester takes its own pending request back with a kind:5, whatever
/// kind it is, though it is no member of the private channel (it has none to
/// be in): the event is deleted and the row goes. Another person's request
/// is not the requester's to delete, and nothing else changes.
/// Mutation: drop the `withdraws_own_request` skip of the membership gate in
/// `ingest_event_in_mode`, or the `own_pending_request` skip in
/// `validate_standard_deletion_event`, or the row delete → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_requester_takes_its_own_pending_request_back() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-withdraw").await;
    let sealed = sealed(&state, &tenant).await;
    let (joiner, other) = (Keys::generate(), Keys::generate());
    let join = plant_request(&state, &tenant, sealed.channel, &joiner, 9021).await;
    let others = plant_request(&state, &tenant, sealed.channel, &other, 9022).await;

    refused_with(delete(&state, &tenant, &joiner, &others).await, "invalid");
    assert!(live(&state, &tenant, &others).await);

    delete(&state, &tenant, &joiner, &join)
        .await
        .expect("the requester withdraws");
    assert!(!live(&state, &tenant, &join).await);
    assert_eq!(rows(&state, &tenant, sealed.channel).await, 1);
    assert!(live(&state, &tenant, &others).await);
}

/// A pending request is not removed by a kind:9005, not even by the channel's
/// owner or the requester: only a requester's own kind:5 takes it back. The
/// request and its row stay.
/// Mutation: drop `refuse_request_record_deletion` from the kind:9005 arm
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_pending_request_is_not_removed_by_a_redaction() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-redact").await;
    let sealed = sealed(&state, &tenant).await;
    let owner = Keys::generate();
    plant_owner(&state, &tenant, sealed.channel, &owner).await;
    let requester = Keys::generate();
    let request = plant_request(&state, &tenant, sealed.channel, &requester, 9021).await;

    refused_with(
        redact(&state, &tenant, &owner, sealed.channel, &request).await,
        &format!("invalid: {PENDING_REQUEST_UNREMOVABLE}"),
    );
    assert!(
        redact(&state, &tenant, &requester, sealed.channel, &request)
            .await
            .is_err()
    );
    assert!(live(&state, &tenant, &request).await);
    assert_eq!(rows(&state, &tenant, sealed.channel).await, 1);
}

/// A pending request is taken back by the key that stored it. A kind:5 may
/// also be sent by the owner of an agent, who may delete the agent's events,
/// but the request is the agent's to withdraw: the deletion rule compares the
/// deleting key with the requester stored with the request, so an owner is
/// refused and the requester is not. A request with no row (withdrawn, or
/// stored in an ordinary channel) and a decided one keep their own rules.
/// Mutation: drop the requester comparison from `refuse_request_record_deletion`
/// → the owner is let through (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_the_requester_withdraws_a_pending_request() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-requester-only").await;
    let sealed = sealed(&state, &tenant).await;
    let agent = Keys::generate();
    let owner = Keys::generate();
    let request = plant_request(&state, &tenant, sealed.channel, &agent, 9021).await;
    let target = state
        .db
        .get_event_by_id_including_deleted_for_event_write(
            buzz_db::Scope::Community(tenant.community()),
            request.id.as_bytes(),
        )
        .await
        .expect("read")
        .expect("the request");
    let check = |actor: &Keys| {
        let (state, target, community) = (state.clone(), target.clone(), tenant.community());
        let actor = actor.public_key().to_bytes();
        async move {
            super::membership_authority::refuse_request_record_deletion(
                &state,
                community,
                &target,
                RequestRecordDeleter::Author,
                &actor,
            )
            .await
        }
    };
    let refused = check(&owner).await.expect_err("an owner is refused");
    assert!(
        refused.to_string().contains(WITHDRAWAL_NOT_BY_REQUESTER),
        "{refused}"
    );
    check(&agent).await.expect("the requester withdraws");
}

/// A decided request and the decision that settled it are kept: neither a
/// kind:5 nor a kind:9005 by anyone who may otherwise delete them, the
/// requester, the authority and the channel's owner, removes them.
/// Mutation: drop the decision arm, or the decided arm, of
/// `refuse_request_record_deletion` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decided_request_and_its_decision_are_kept() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-kept").await;
    let sealed = sealed(&state, &tenant).await;
    let owner = Keys::generate();
    plant_owner(&state, &tenant, sealed.channel, &owner).await;
    plant_owner(&state, &tenant, sealed.channel, &sealed.authority).await;
    let requester = Keys::generate();
    plant_owner(&state, &tenant, sealed.channel, &requester).await;
    let request = plant_request(&state, &tenant, sealed.channel, &requester, 9021).await;
    let decision = decide(&state, &tenant, &sealed, &request, &[]).await;
    let kept = format!("invalid: {REQUEST_RECORD_UNDELETABLE}");

    refused_with(delete(&state, &tenant, &requester, &request).await, &kept);
    refused_with(
        delete(&state, &tenant, &sealed.authority, &decision).await,
        &kept,
    );
    for target in [&request, &decision] {
        refused_with(
            redact(&state, &tenant, &owner, sealed.channel, target).await,
            &kept,
        );
    }
    assert!(live(&state, &tenant, &request).await);
    assert!(live(&state, &tenant, &decision).await);
    assert_eq!(rows(&state, &tenant, sealed.channel).await, 1);
}

/// A kind:5 skips the channel's membership gate only when every event it
/// names is its sender's own pending request. A removed member's deletion of
/// their request plus one of their own messages in the private channel is not
/// that: the gate decides for the whole event. Ingest takes one target per
/// kind:5, so the two-target event is refused outright (and nothing is
/// deleted), while `withdraws_only_own_requests` is what keeps the gate right
/// for any list of targets.
/// Mutation: accept a list in `withdraws_only_own_requests` when any target is
/// an own pending request (instead of all) → the unit half goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_kind_5_skips_the_membership_gate_only_for_own_pending_requests() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-withdraw-multi").await;
    let sealed = sealed(&state, &tenant).await;
    let removed = Keys::generate();
    let request = plant_request(&state, &tenant, sealed.channel, &removed, 9021).await;
    // A message the removed member wrote while they were a member.
    let message = signed(&removed, 9, sealed.channel, &[]);
    store(&state, &tenant, sealed.channel, &message).await;
    let actor = removed.public_key().to_bytes().to_vec();

    let mut found = Vec::new();
    for event in [&request, &message] {
        found.push(
            crate::handlers::side_effects::authorized_standard_deletion_target(
                &tenant,
                &state,
                &actor,
                event.id.as_bytes().as_slice(),
            )
            .await
            .expect("lookup")
            .expect("the author may delete their own events"),
        );
    }
    let community = tenant.community();
    let only = |targets: &[buzz_core::StoredEvent]| {
        let (state, actor) = (state.clone(), actor.clone());
        let targets = targets.to_vec();
        async move {
            crate::handlers::membership_authority::withdraws_only_own_requests(
                &state, community, &targets, &actor,
            )
            .await
            .expect("decide")
        }
    };
    assert!(only(&found[..1]).await, "the request alone is a withdrawal");
    assert!(!only(&found).await, "a message with it is not");
    assert!(!only(&found[1..]).await, "a message alone is not");
    assert!(!only(&[]).await, "no target is not");

    // The same event through ingest: refused as a whole.
    let both = EventBuilder::new(Kind::Custom(5), "")
        .tags([Tag::event(request.id), Tag::event(message.id)])
        .sign_with_keys(&removed)
        .expect("sign deletion");
    refused_with(
        publish(&state, &tenant, &removed, both).await,
        "exactly one target",
    );
    assert!(live(&state, &tenant, &request).await);
    assert!(live(&state, &tenant, &message).await);
    assert_eq!(rows(&state, &tenant, sealed.channel).await, 1);
}

/// An ordinary channel's kind:9021 is deleted by its author as before, and
/// an archived channel's pending request stays until it is unarchived (the
/// archive gate runs before the withdrawal rule).
/// Mutation: none for the first half, which pins that nothing changed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn ordinary_deletions_are_unchanged_and_an_archived_channel_keeps_its_requests() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-scope").await;
    let creator = Keys::generate();
    let ordinary = create_channel(&state, &tenant, &creator, &[&["visibility", "open"]]).await;
    let join = signed(&creator, 9021, ordinary, &[]);
    store(&state, &tenant, ordinary, &join).await;
    delete(&state, &tenant, &creator, &join)
        .await
        .expect("an ordinary channel's author deletes its own 9021");
    assert!(!live(&state, &tenant, &join).await);

    let sealed = sealed(&state, &tenant).await;
    let requester = Keys::generate();
    let request = plant_request(&state, &tenant, sealed.channel, &requester, 9021).await;
    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(sealed.channel)
        .execute(state.db.pool())
        .await
        .expect("archive");
    let refused = delete(&state, &tenant, &requester, &request).await;
    refused_with(refused, "invalid");
    assert!(live(&state, &tenant, &request).await);
    assert_eq!(rows(&state, &tenant, sealed.channel).await, 1);
}
