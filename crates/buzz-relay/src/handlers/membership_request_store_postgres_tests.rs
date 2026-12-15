//! Postgres-backed tests for storing membership requests (NIP-MA) through
//! the real ingest path: each of the four kinds is stored pending and applies
//! nothing, a request that changes nothing is answered and dropped, the
//! checks are the ordinary ones, and a key's pending requests are capped.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, create_channel, edit_channel, state};
use super::groups::GROUP_PEOPLE_ONLY;
use super::groups_postgres_tests::person_and_agent;
use super::membership_authority_list_postgres_tests::{
    list_signed, now, publish, publish_message, roster, Sealed,
};
use super::membership_authority_postgres_tests::{
    added_notices, member_rows, refused_with, with_flag,
};
use super::membership_request_postgres_tests::{decide, rows, signed};
use super::membership_request_read_postgres_tests::{assert_reads, filter, ids};
use crate::state::AppState;

/// A channel that names a fresh authority, with `extra` create tags.
pub(super) async fn authority_channel(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    extra: &[&[&str]],
) -> Sealed {
    let (creator, authority) = (Keys::generate(), Keys::generate());
    let named = authority.public_key().to_hex();
    let authority_tag = ["membership_authority", named.as_str()];
    let mut tags: Vec<&[&str]> = vec![&authority_tag];
    tags.extend_from_slice(extra);
    let channel = create_channel(state, tenant, &creator, &tags).await;
    Sealed {
        authority,
        creator,
        channel,
    }
}

/// The authority publishes a list of `members` (key, role) dated `at`.
pub(super) async fn publish_list(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    sealed: &Sealed,
    at: u64,
    members: &[(&Keys, &str)],
) {
    let hexes: Vec<(String, &str)> = members
        .iter()
        .map(|(keys, role)| (keys.public_key().to_hex(), *role))
        .collect();
    let pairs: Vec<(&str, &str)> = hexes.iter().map(|(k, r)| (k.as_str(), *r)).collect();
    let channel_type: String = sqlx::query_scalar(
        "SELECT channel_type::text FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(sealed.channel)
    .fetch_one(state.db.pool())
    .await
    .expect("channel type");
    let event = list_signed(tenant, sealed, &sealed.authority, at, &pairs, |tags| {
        tags.retain(|tag| tag[0] != "t");
        tags.push(vec!["t".into(), channel_type]);
    });
    publish(state, tenant, &sealed.authority, event)
        .await
        .expect("publish the list");
}

/// Ingest a request of `kind` that `signer` signs; `Ok` is the relay's `OK`
/// message.
pub(super) async fn send(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    signer: &Keys,
    kind: u16,
    channel: Uuid,
    extra: &[&[&str]],
) -> Result<String, String> {
    publish_message(state, tenant, signer, signed(signer, kind, channel, extra)).await
}

pub(super) fn hex(keys: &Keys) -> String {
    keys.public_key().to_hex()
}

pub(super) async fn events_in(state: &AppState, tenant: &TenantContext, channel: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND channel_id = $2")
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .fetch_one(state.db.pool())
        .await
        .expect("count events")
}

pub(super) fn pending(result: Result<String, String>) {
    let message = result.expect("accepted");
    assert!(message.starts_with("pending:"), "{message:?}");
}

/// Every request kind is stored pending: `OK` starts with `pending:`, the
/// event and its row are written, and nothing else is: the roster is the
/// list's, no member row and no notice is made, and no other event is
/// stored. Sending the same request again while it is pending is told
/// `pending:` again (a retry after a lost receipt).
/// Mutation: make `authority_request` false in `ingest_event_in_mode` → the
/// request falls through to the ordinary path, which is refused → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn each_request_kind_is_stored_pending_and_applies_nothing() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-store").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let (owner, member, joiner, newcomer) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    publish_list(
        &state,
        &tenant,
        &sealed,
        now(),
        &[(&owner, "owner"), (&member, "member")],
    )
    .await;
    let channel = sealed.channel;
    let (roster_before, events_before, members_before, notices_before) = (
        roster(&state, &tenant, channel).await,
        events_in(&state, &tenant, channel).await,
        member_rows(&state, &tenant, channel).await,
        added_notices(&state, &tenant, channel).await,
    );

    let join = signed(&joiner, 9021, channel, &[]);
    pending(publish_message(&state, &tenant, &joiner, join.clone()).await);
    pending(publish_message(&state, &tenant, &joiner, join).await);
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&newcomer)]],
        )
        .await,
    );
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9001,
            channel,
            &[&["p", &hex(&member)]],
        )
        .await,
    );
    pending(send(&state, &tenant, &member, 9022, channel, &[]).await);

    assert_eq!(rows(&state, &tenant, channel).await, 4);
    assert_eq!(events_in(&state, &tenant, channel).await, events_before + 4);
    assert_eq!(roster(&state, &tenant, channel).await, roster_before);
    assert_eq!(member_rows(&state, &tenant, channel).await, members_before);
    assert_eq!(
        added_notices(&state, &tenant, channel).await,
        notices_before
    );
}

/// A request that would change nothing gets an empty, accepted `OK` and is
/// not stored: a join from someone on the list at any role, a put of someone
/// already listed at the role it asks for, a removal of someone already off
/// it. A put that asks for another role than the person has is stored.
/// Mutation: drop the `AlreadyMember` arm, the put's `changes` test or the
/// remove's all-off test in `membership_request::decide` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_request_that_would_change_nothing_is_answered_and_not_stored() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-noop").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let (owner, member, stranger) = (Keys::generate(), Keys::generate(), Keys::generate());
    publish_list(
        &state,
        &tenant,
        &sealed,
        now(),
        &[(&owner, "owner"), (&member, "member")],
    )
    .await;
    let channel = sealed.channel;

    let answered = |result: Result<String, String>| assert_eq!(result.as_deref(), Ok(""));
    answered(send(&state, &tenant, &member, 9021, channel, &[]).await);
    answered(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&member)]],
        )
        .await,
    );
    answered(
        send(
            &state,
            &tenant,
            &owner,
            9001,
            channel,
            &[&["p", &hex(&stranger)]],
        )
        .await,
    );
    assert_eq!(rows(&state, &tenant, channel).await, 0);

    pending(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&member), "admin"]],
        )
        .await,
    );
    assert_eq!(rows(&state, &tenant, channel).await, 1);
}

/// The ordinary checks apply, and a put or remove that names several people
/// is refused whole when any one of them is refused: a private channel
/// takes no join; `admin_adds` limits who may put; a group refuses an agent;
/// a member can't remove an owner. Nothing is written by a refusal; a put
/// or remove that names an outsider and a member is stored with both.
/// Mutation: stop refusing in the put's or remove's `refused` arms of
/// `membership_request::decide` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_ordinary_checks_apply_and_a_batch_is_refused_whole() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-checks").await;

    // A private channel takes no join, by the ingest's own refusal.
    let private = authority_channel(&state, &tenant, &[&["visibility", "private"]]).await;
    let (owner, member, stranger, other) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    publish_list(
        &state,
        &tenant,
        &private,
        now(),
        &[(&owner, "owner"), (&member, "member")],
    )
    .await;
    refused_with(
        send(&state, &tenant, &stranger, 9021, private.channel, &[])
            .await
            .map(drop),
        "restricted: channel is private",
    );
    // ...but a member's put is the way in.
    pending(
        send(
            &state,
            &tenant,
            &member,
            9000,
            private.channel,
            &[&["p", &hex(&stranger)]],
        )
        .await,
    );
    assert_eq!(rows(&state, &tenant, private.channel).await, 1);

    // With `admin_adds` only an owner or admin may put or join.
    let adds = authority_channel(&state, &tenant, &[&["admin_adds", "true"]]).await;
    publish_list(
        &state,
        &tenant,
        &adds,
        now(),
        &[(&owner, "owner"), (&member, "member")],
    )
    .await;
    refused_with(
        send(
            &state,
            &tenant,
            &member,
            9000,
            adds.channel,
            &[&["p", &hex(&other)]],
        )
        .await
        .map(drop),
        "invalid",
    );
    refused_with(
        send(&state, &tenant, &stranger, 9021, adds.channel, &[])
            .await
            .map(drop),
        "only owners and admins",
    );
    assert_eq!(rows(&state, &tenant, adds.channel).await, 0);
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            adds.channel,
            &[&["p", &hex(&other)]],
        )
        .await,
    );

    // A group holds people: one agent in a put refuses the whole put.
    let group = authority_channel(&state, &tenant, &[&["channel_type", "group"]]).await;
    publish_list(&state, &tenant, &group, now(), &[(&owner, "owner")]).await;
    let (person, agent) = person_and_agent(&state, &tenant).await;
    refused_with(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            group.channel,
            &[&["p", &hex(&person)], &["p", &hex(&agent)]],
        )
        .await
        .map(drop),
        GROUP_PEOPLE_ONLY,
    );
    assert_eq!(rows(&state, &tenant, group.channel).await, 0);
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            group.channel,
            &[&["p", &hex(&person)]],
        )
        .await,
    );

    // A member can't remove an owner, so a remove that names one along with
    // someone it may remove (or who is already off the list) is refused whole.
    let plain = authority_channel(&state, &tenant, &[]).await;
    publish_list(
        &state,
        &tenant,
        &plain,
        now(),
        &[(&owner, "owner"), (&member, "member")],
    )
    .await;
    let (member_hex, owner_hex, stranger_hex) = (hex(&member), hex(&owner), hex(&stranger));
    let both: [&[&str]; 2] = [&["p", &stranger_hex], &["p", &owner_hex]];
    let result = send(&state, &tenant, &member, 9001, plain.channel, &both).await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(rows(&state, &tenant, plain.channel).await, 0);
    let mixed: [&[&str]; 2] = [&["p", &member_hex], &["p", &stranger_hex]];
    pending(send(&state, &tenant, &owner, 9001, plain.channel, &mixed).await);
    assert_eq!(rows(&state, &tenant, plain.channel).await, 1);
}

/// A key's pending requests are capped across all four kinds, per key and
/// per channel; the next one is `rate-limited:` and writes nothing. And no
/// request is stored while the channel is archived, a leave included.
/// Mutation: drop the count in `store_request` → RED. (A leave is refused
/// twice, by the ingest archive gate and again under the lock; each guard is
/// bound alone, the second in `buzz-db`.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn pending_requests_are_capped_per_key_and_none_is_stored_while_archived() {
    let mut state = (*with_flag(&state().await, true)).clone();
    let mut config = (*state.config).clone();
    config.membership_authority_max_pending_per_key = 2;
    state.config = Arc::new(config);
    let state = Arc::new(state);
    let tenant = community(&state, "request-cap").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let (owner, member) = (Keys::generate(), Keys::generate());
    publish_list(
        &state,
        &tenant,
        &sealed,
        now(),
        &[(&owner, "owner"), (&member, "member")],
    )
    .await;
    let channel = sealed.channel;

    pending(
        send(
            &state,
            &tenant,
            &member,
            9000,
            channel,
            &[&["p", &hex(&Keys::generate())]],
        )
        .await,
    );
    pending(send(&state, &tenant, &member, 9022, channel, &[]).await);
    let third = send(
        &state,
        &tenant,
        &member,
        9000,
        channel,
        &[&["p", &hex(&Keys::generate())]],
    )
    .await;
    refused_with(third.map(drop), "rate-limited:");
    assert_eq!(rows(&state, &tenant, channel).await, 2);
    // Another key has its own allowance.
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&Keys::generate())]],
        )
        .await,
    );

    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .execute(state.db.pool())
        .await
        .expect("archive");
    let leaver = Keys::generate();
    publish_list(
        &state,
        &tenant,
        &sealed,
        now() + 1,
        &[(&owner, "owner"), (&leaver, "member")],
    )
    .await;
    refused_with(
        send(&state, &tenant, &leaver, 9022, channel, &[])
            .await
            .map(drop),
        "archived",
    );
    refused_with(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&Keys::generate())]],
        )
        .await
        .map(drop),
        "archived",
    );
    assert_eq!(rows(&state, &tenant, channel).await, 3);
}

/// A retry after a lost receipt is told `pending:` whether it replays the event
/// or signs the same request again a second later, also for a key at the cap
/// with that one request stored, and neither stores a second row. A different
/// request of the same key (other people or other roles) is a new one and
/// meets the cap. Once the authority has decided the request, a replay
/// is a plain duplicate.
/// Mutation: drop the equivalence check before the cap in `store_request` → the
/// re-signed retry is `rate-limited:` (RED); answer the replay `Duplicate` for a
/// pending request → the replay is `duplicate:` (RED); answer a retry with its
/// own id instead of the stored request's (`Outcome::AlreadyPending`) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retry_of_a_pending_request_is_answered_pending_even_at_the_cap() {
    let mut state = (*with_flag(&state().await, true)).clone();
    let mut config = (*state.config).clone();
    config.membership_authority_max_pending_per_key = 1;
    state.config = Arc::new(config);
    let state = Arc::new(state);
    let tenant = community(&state, "request-retry").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let (owner, member) = (Keys::generate(), Keys::generate());
    publish_list(
        &state,
        &tenant,
        &sealed,
        now(),
        &[(&owner, "owner"), (&member, "member")],
    )
    .await;
    let channel = sealed.channel;
    let joiner = Keys::generate();

    // Every answer names the stored request: the one the authority decides.
    let first = signed(&joiner, 9021, channel, &[]);
    assert_eq!(
        publish_message(&state, &tenant, &joiner, first.clone()).await,
        Ok(format!("pending: {}", first.id.to_hex()))
    );
    // The same event again: pending, though the key is at its cap of one.
    assert_eq!(
        publish_message(&state, &tenant, &joiner, first.clone()).await,
        Ok(format!("pending: {}", first.id.to_hex()))
    );
    // The same join signed again later (a new id): pending, nothing stored.
    let resigned = EventBuilder::new(Kind::Custom(9021), "")
        .tags([Tag::parse(["h", &channel.to_string()]).expect("h tag")])
        .custom_created_at(nostr::Timestamp::from(first.created_at.as_secs() + 2))
        .sign_with_keys(&joiner)
        .expect("sign");
    assert_ne!(resigned.id, first.id);
    assert_eq!(
        publish_message(&state, &tenant, &joiner, resigned).await,
        Ok(format!("pending: {}", first.id.to_hex())),
        "the retry is told the id of the request it joined, not its own"
    );
    assert_eq!(rows(&state, &tenant, channel).await, 1);
    // The same kind naming other people is a different request.
    let (one, two) = (Keys::generate(), Keys::generate());
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&one)]],
        )
        .await,
    );
    refused_with(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&two)]],
        )
        .await
        .map(drop),
        "rate-limited:",
    );
    // A different role for the same person is a different request too.
    refused_with(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&one), "admin"]],
        )
        .await
        .map(drop),
        "rate-limited:",
    );
    assert_eq!(rows(&state, &tenant, channel).await, 2);
}

/// `earlier` signed again a few seconds later: the same request with an id of
/// its own, as a client's retry is.
fn resigned(keys: &Keys, earlier: &Event) -> Event {
    EventBuilder::new(earlier.kind, earlier.content.clone())
        .tags(earlier.tags.iter().cloned())
        .custom_created_at(nostr::Timestamp::from(earlier.created_at.as_secs() + 5))
        .sign_with_keys(keys)
        .expect("sign")
}

/// A retry is judged by the reading ingest stored the request by
/// (`request_shape`): the signer for a kind:9021 and 9022, the distinct keys
/// for a kind:9001, the first role of each key for a kind:9000. A relay hint on
/// a `p` tag (the third element of a kind:9001's, which only a kind:9000 reads
/// as a role), a repeated or reordered tag, or a stray `p` on a join change
/// nothing, so the retry is `pending:` and stores no second row, at the cap
/// of one. Another role of a kind:9000 is another request and meets the cap.
/// Mutation: compare a retry by the raw tags, or read a `p` tag's third element
/// as a role whatever the kind, in `same_request` → the hinted retries are
/// `rate-limited:` (RED); read none of a kind:9000's roles → the role change is
/// answered `pending:` (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retry_is_the_same_request_whatever_its_hint_and_order() {
    let mut state = (*with_flag(&state().await, true)).clone();
    let mut config = (*state.config).clone();
    config.membership_authority_max_pending_per_key = 1;
    state.config = Arc::new(config);
    let state = Arc::new(state);
    let tenant = community(&state, "request-retry-shape").await;
    let hint = "wss://relay.example";
    let (a, b) = (Keys::generate(), Keys::generate());
    // Each case is a fresh channel with its own signer at the cap of one; the
    // people it removes or leaves are on its list, so the request changes
    // something and is stored.
    let channel_with = |members: Vec<(Keys, &'static str)>| {
        let (state, tenant) = (state.clone(), &tenant);
        async move {
            let sealed = authority_channel(&state, tenant, &[&["visibility", "open"]]).await;
            let owner = Keys::generate();
            let mut list: Vec<(&Keys, &str)> = vec![(&owner, "owner")];
            list.extend(members.iter().map(|(keys, role)| (keys, *role)));
            publish_list(&state, tenant, &sealed, now(), &list).await;
            (sealed.channel, owner)
        }
    };

    // A kind:9001 retried with a hint, with the keys reordered, with one
    // repeated.
    let (channel, owner) = channel_with(vec![(a.clone(), "member"), (b.clone(), "member")]).await;
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9001,
            channel,
            &[&["p", &hex(&a)], &["p", &hex(&b)]],
        )
        .await,
    );
    for retry in [
        vec![vec!["p", &hex(&a), hint], vec!["p", &hex(&b)]],
        vec![vec!["p", &hex(&b)], vec!["p", &hex(&a)]],
        vec![
            vec!["p", &hex(&a)],
            vec!["p", &hex(&b), hint],
            vec!["p", &hex(&a), "other"],
        ],
    ] {
        let retry: Vec<&[&str]> = retry.iter().map(Vec::as_slice).collect();
        pending(send(&state, &tenant, &owner, 9001, channel, &retry).await);
    }
    assert_eq!(rows(&state, &tenant, channel).await, 1);
    // Another person is another request.
    refused_with(
        send(&state, &tenant, &owner, 9001, channel, &[&["p", &hex(&a)]])
            .await
            .map(drop),
        "rate-limited:",
    );

    // A kind:9021 and a kind:9022 are the signer's, whatever `p` they carry.
    for kind in [9021u16, 9022] {
        let signer = Keys::generate();
        // Only a leave needs its signer on the list: a join by a member would
        // change nothing.
        let on_list = if kind == 9022 {
            vec![(signer.clone(), "member")]
        } else {
            Vec::new()
        };
        let (channel, _owner) = channel_with(on_list).await;
        pending(send(&state, &tenant, &signer, kind, channel, &[]).await);
        pending(
            send(
                &state,
                &tenant,
                &signer,
                kind,
                channel,
                &[&["p", &hex(&signer), hint]],
            )
            .await,
        );
        assert_eq!(rows(&state, &tenant, channel).await, 1, "{kind}");
    }

    // A kind:9000's role is the first one a key is given: a hint is no role
    // (there is none to give), a later role for the same key changes nothing,
    // and another first role is another request.
    let (channel, owner) = channel_with(Vec::new()).await;
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&a), "member"]],
        )
        .await,
    );
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&a), "member"], &["p", &hex(&a), "admin"]],
        )
        .await,
    );
    assert_eq!(rows(&state, &tenant, channel).await, 1);
    refused_with(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&a), "admin"]],
        )
        .await
        .map(drop),
        "rate-limited:",
    );
    refused_with(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&a), "admin"], &["p", &hex(&a), "member"]],
        )
        .await
        .map(drop),
        "rate-limited:",
    );
    assert_eq!(rows(&state, &tenant, channel).await, 1);
}

/// A request is pending until the authority decides it, whatever the lists say:
/// when the authority's list already carries the change (the approving list
/// came before its decision), a retry of the request is still told
/// `pending:` with the id of the stored request, not an empty success, while a
/// request that matches nothing pending and would change nothing is still
/// answered empty and stored nowhere.
/// Mutation: look for the equivalent pending request only after the no-op
/// verdict in `store_request` → the retry is answered empty (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retry_between_the_approving_list_and_its_decision_is_still_pending() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-retry-noop").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let (owner, newcomer, other) = (Keys::generate(), Keys::generate(), Keys::generate());
    let t = now();
    publish_list(&state, &tenant, &sealed, t - 100, &[(&owner, "owner")]).await;
    let channel = sealed.channel;
    let tags: &[&[&str]] = &[&["p", &hex(&newcomer)]];
    let first = signed(&owner, 9000, channel, tags);
    assert_eq!(
        publish_message(&state, &tenant, &owner, first.clone()).await,
        Ok(format!("pending: {}", first.id.to_hex()))
    );

    // The authority's list adds the person before it decides the request.
    publish_list(
        &state,
        &tenant,
        &sealed,
        t - 50,
        &[(&owner, "owner"), (&newcomer, "member"), (&other, "member")],
    )
    .await;
    assert_eq!(
        publish_message(&state, &tenant, &owner, resigned(&owner, &first)).await,
        Ok(format!("pending: {}", first.id.to_hex())),
        "a re-signed retry"
    );
    assert_eq!(rows(&state, &tenant, channel).await, 1);
    // Nothing pending matches this one, and it changes nothing: answered empty.
    assert_eq!(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel,
            &[&["p", &hex(&other)]]
        )
        .await,
        Ok(String::new())
    );
    assert_eq!(rows(&state, &tenant, channel).await, 1);
}

/// The same for a removal (kind:9001) and a join (kind:9021): the check for an
/// equivalent pending request is one path for every request kind, made before
/// the no-op verdict. A removal retried after the list already dropped its
/// target, and a join retried after the list already names the joiner, is told
/// `pending: <original id>` and stores nothing.
/// Mutation: look for the equivalent pending request only after the no-op
/// verdict → both retries are answered empty (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_removal_or_join_retried_after_the_list_carries_it_is_still_pending() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-retry-noop-kinds").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let (owner, target, joiner) = (Keys::generate(), Keys::generate(), Keys::generate());
    let t = now();
    publish_list(
        &state,
        &tenant,
        &sealed,
        t - 100,
        &[(&owner, "owner"), (&target, "member")],
    )
    .await;
    let channel = sealed.channel;
    let removal = signed(&owner, 9001, channel, &[&["p", &hex(&target)]]);
    let join = signed(&joiner, 9021, channel, &[]);
    for (event, who) in [(&removal, &owner), (&join, &joiner)] {
        assert_eq!(
            publish_message(&state, &tenant, who, event.clone()).await,
            Ok(format!("pending: {}", event.id.to_hex()))
        );
    }
    // The authority's list already carries both changes.
    publish_list(
        &state,
        &tenant,
        &sealed,
        t - 50,
        &[(&owner, "owner"), (&joiner, "member")],
    )
    .await;
    assert_eq!(
        send(
            &state,
            &tenant,
            &owner,
            9001,
            channel,
            &[&["p", &hex(&target)]]
        )
        .await,
        Ok(format!("pending: {}", removal.id.to_hex())),
        "a 9001 retry"
    );
    assert_eq!(
        send(&state, &tenant, &joiner, 9021, channel, &[]).await,
        Ok(format!("pending: {}", join.id.to_hex())),
        "a 9021 retry"
    );
    assert_eq!(rows(&state, &tenant, channel).await, 2);
}

/// An owner or an admin on the list edits a channel's `join_role` with a
/// kind:9002, which is accepted in a channel with an authority (only a
/// `membership_authority` tag is refused), and the edit changes what a join
/// would give without making a join apply: a person's kind:9021 in a stream
/// is still stored pending with no member row.
///
/// A group follows the channel rules since #10464. With `admin_adds` on, its
/// default, a join is refused for everyone and an agent can't be put in it.
/// With it off, whether created so or turned off by an edit, a person's
/// kind:9021 and a member's kind:9000 of a person are stored pending as in a
/// stream, an agent's kind:9021 and a member's kind:9000 of an agent or a
/// bot are refused as people-only, nothing is applied, and turning
/// `admin_adds` back on refuses joins again.
/// Mutation: refuse any kind:9002 in a channel with an authority (in the
/// 9002 arm of `validate_admin_event`) → the edits go RED. Drop the group
/// people check in `decide` (`group_owner` always `None`), or read
/// `admin_adds` as always on in its `PutChannel` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_join_role_edit_is_accepted_in_an_authority_channel_and_joins_stay_requests() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-join-role").await;
    let (owner, admin, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let join_role = |channel: Uuid| {
        let state = state.clone();
        let tenant = tenant.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT join_role::text FROM channels WHERE community_id = $1 AND id = $2",
            )
            .bind(tenant.community().as_uuid())
            .bind(channel)
            .fetch_one(state.db.pool())
            .await
            .expect("join_role")
        }
    };

    for channel_type in ["group", "stream"] {
        let sealed = authority_channel(
            &state,
            &tenant,
            &[&["channel_type", channel_type], &["join_role", "member"]],
        )
        .await;
        publish_list(
            &state,
            &tenant,
            &sealed,
            now(),
            &[(&owner, "owner"), (&admin, "admin"), (&member, "member")],
        )
        .await;
        let channel = sealed.channel;
        assert_eq!(join_role(channel).await, "member", "{channel_type}");

        edit_channel(&state, &tenant, &owner, channel, &[&["join_role", "guest"]])
            .await
            .unwrap_or_else(|error| panic!("{channel_type}: owner edit: {error}"));
        assert_eq!(join_role(channel).await, "guest", "{channel_type}");
        edit_channel(
            &state,
            &tenant,
            &admin,
            channel,
            &[&["join_role", "member"]],
        )
        .await
        .unwrap_or_else(|error| panic!("{channel_type}: admin edit: {error}"));
        assert_eq!(join_role(channel).await, "member", "{channel_type}");
        edit_channel(&state, &tenant, &admin, channel, &[&["join_role", "guest"]])
            .await
            .unwrap_or_else(|error| panic!("{channel_type}: admin edit: {error}"));
        assert_eq!(join_role(channel).await, "guest", "{channel_type}");

        let people = member_rows(&state, &tenant, channel).await;
        let joiner = Keys::generate();
        let result = send(&state, &tenant, &joiner, 9021, channel, &[]).await;
        if channel_type == "stream" {
            pending(result);
            assert_eq!(rows(&state, &tenant, channel).await, 1);
        } else {
            refused_with(result.map(drop), "only owners and admins");
            let (_, agent) = person_and_agent(&state, &tenant).await;
            refused_with(
                send(&state, &tenant, &agent, 9021, channel, &[])
                    .await
                    .map(drop),
                "only owners and admins",
            );
            refused_with(
                send(
                    &state,
                    &tenant,
                    &owner,
                    9000,
                    channel,
                    &[&["p", &hex(&agent)]],
                )
                .await
                .map(drop),
                GROUP_PEOPLE_ONLY,
            );
            assert_eq!(rows(&state, &tenant, channel).await, 0);

            // Turned off by an edit, the group takes requests like a stream.
            edit_channel(
                &state,
                &tenant,
                &admin,
                channel,
                &[&["admin_adds", "false"]],
            )
            .await
            .expect("an admin turns admin_adds off");
            group_with_admin_adds_off(&state, &tenant, channel, &owner, &member).await;
            assert_eq!(rows(&state, &tenant, channel).await, 2);
            // Turned back on, it refuses joins again.
            edit_channel(&state, &tenant, &owner, channel, &[&["admin_adds", "true"]])
                .await
                .expect("an owner turns admin_adds on");
            refused_with(
                send(&state, &tenant, &Keys::generate(), 9021, channel, &[])
                    .await
                    .map(drop),
                "only owners and admins",
            );
            assert_eq!(rows(&state, &tenant, channel).await, 2);
        }
        assert_eq!(member_rows(&state, &tenant, channel).await, people);
    }

    // A group created with `admin_adds` off takes requests from the start.
    let created = authority_channel(
        &state,
        &tenant,
        &[&["channel_type", "group"], &["admin_adds", "false"]],
    )
    .await;
    publish_list(
        &state,
        &tenant,
        &created,
        now(),
        &[(&owner, "owner"), (&admin, "admin"), (&member, "member")],
    )
    .await;
    let people = member_rows(&state, &tenant, created.channel).await;
    group_with_admin_adds_off(&state, &tenant, created.channel, &owner, &member).await;
    assert_eq!(rows(&state, &tenant, created.channel).await, 2);
    assert_eq!(member_rows(&state, &tenant, created.channel).await, people);
}

/// What a group with `admin_adds` off decides about requests: a person's
/// join and a member's put of a person are stored pending (two rows), and
/// an agent's join and a member's put of an agent or a bot are refused as
/// people-only, with no member row written.
async fn group_with_admin_adds_off(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: Uuid,
    owner: &Keys,
    member: &Keys,
) {
    let (people, stored) = (
        member_rows(state, tenant, channel).await,
        rows(state, tenant, channel).await,
    );
    let (_, agent) = person_and_agent(state, tenant).await;
    pending(send(state, tenant, &Keys::generate(), 9021, channel, &[]).await);
    pending(
        send(
            state,
            tenant,
            member,
            9000,
            channel,
            &[&["p", &hex(&Keys::generate())]],
        )
        .await,
    );
    refused_with(
        send(state, tenant, &agent, 9021, channel, &[])
            .await
            .map(drop),
        GROUP_PEOPLE_ONLY,
    );
    for target in [vec!["p".to_owned(), hex(&agent)], {
        vec!["p".into(), hex(&Keys::generate()), "bot".into()]
    }] {
        let tag: Vec<&str> = target.iter().map(String::as_str).collect();
        refused_with(
            send(state, tenant, member, 9000, channel, &[&tag])
                .await
                .map(drop),
            GROUP_PEOPLE_ONLY,
        );
    }
    // An owner's put of an agent is refused too.
    refused_with(
        send(state, tenant, owner, 9000, channel, &[&["p", &hex(&agent)]])
            .await
            .map(drop),
        GROUP_PEOPLE_ONLY,
    );
    assert_eq!(rows(state, tenant, channel).await, stored + 2);
    assert_eq!(member_rows(state, tenant, channel).await, people);
}

/// The same request gets the same verdict in a channel with an authority as
/// in an ordinary one with the same people in it: accepted in both, or
/// refused in both with the same reason. Across open and private channels,
/// `admin_adds` on and off, the four kinds, and an owner, an admin, a member
/// and an outsider as sender. The accepted ones differ only in what they do
/// (applied, or stored for the authority), which the other tests pin.
/// Mutation: drop the requested role from the put arm's `decide_put_target`
/// call in `membership_request::decide`, or make its remove arm allow
/// everyone → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_request_gets_the_verdict_the_same_event_gets_in_an_ordinary_channel() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-differential").await;
    let mut compared = 0;
    for visibility in ["open", "private"] {
        for admin_adds in [false, true] {
            for kind in [9000_u16, 9001, 9021, 9022] {
                for actor_role in ["owner", "admin", "member", "outsider"] {
                    let people: Vec<Keys> = (0..7).map(|_| Keys::generate()).collect();
                    let [owner, admin, member, outsider, other, newcomer, co_owner] =
                        <[Keys; 7]>::try_from(people).expect("seven keys");
                    let actor = match actor_role {
                        "owner" => &owner,
                        "admin" => &admin,
                        "member" => &member,
                        _ => &outsider,
                    };
                    let vis = ["visibility", visibility];
                    let mut tags: Vec<&[&str]> = vec![&vis];
                    if admin_adds {
                        tags.push(&["admin_adds", "true"]);
                    }

                    // The ordinary channel, built by its creator.
                    let ordinary = create_channel(&state, &tenant, &owner, &tags).await;
                    for (key, role) in [
                        (&admin, "admin"),
                        (&member, "member"),
                        (&other, "member"),
                        (&co_owner, "owner"),
                    ] {
                        send(
                            &state,
                            &tenant,
                            &owner,
                            9000,
                            ordinary,
                            &[&["p", &hex(key), role]],
                        )
                        .await
                        .expect("seed the ordinary channel");
                    }

                    // The channel with an authority, listing the same people.
                    let authority = Keys::generate();
                    let named = hex(&authority);
                    let authority_tag = ["membership_authority", named.as_str()];
                    let mut sealed_tags = tags.clone();
                    sealed_tags.push(&authority_tag);
                    let creator = Keys::generate();
                    let channel = create_channel(&state, &tenant, &creator, &sealed_tags).await;
                    let sealed = Sealed {
                        authority,
                        creator,
                        channel,
                    };
                    publish_list(
                        &state,
                        &tenant,
                        &sealed,
                        now(),
                        &[
                            (&owner, "owner"),
                            (&admin, "admin"),
                            (&member, "member"),
                            (&other, "member"),
                            (&co_owner, "owner"),
                        ],
                    )
                    .await;

                    // A put asks for `admin`: only an owner or admin may grant it.
                    let put = ["p", &hex(&newcomer), "admin"];
                    let remove = ["p", &hex(&other)];
                    let extra: Vec<&[&str]> = match kind {
                        9000 => vec![&put],
                        9001 => vec![&remove],
                        _ => vec![],
                    };
                    let verdict = |result: Result<String, String>| match result {
                        Ok(_) => "accepted".to_owned(),
                        Err(reason) => reason,
                    };
                    let ordinary_verdict =
                        verdict(send(&state, &tenant, actor, kind, ordinary, &extra).await);
                    let sealed_verdict =
                        verdict(send(&state, &tenant, actor, kind, sealed.channel, &extra).await);
                    // The one named difference: the spec lists a leave by
                    // someone already off the list among the requests that
                    // change nothing and get an `OK`, where an ordinary
                    // channel refuses it (`decide`'s leave arm).
                    let ordinary_verdict = if kind == 9022
                        && actor_role == "outsider"
                        && ordinary_verdict.contains("not an active member")
                    {
                        "accepted".to_owned()
                    } else {
                        ordinary_verdict
                    };
                    assert_eq!(
                        sealed_verdict, ordinary_verdict,
                        "{visibility} admin_adds={admin_adds} kind {kind} by {actor_role}"
                    );
                    compared += 1;
                }
            }
        }
    }
    assert_eq!(compared, 64);
}

/// An agent's verified owner who is only a member may ask to remove the agent
/// that holds the channel's owner role: the kind:9001 is stored pending and
/// applies nothing, so nobody is promoted in the agent's place. Another member
/// may not ask.
/// Mutation: treat `CheckOwnsOwnerAgent` as refused in `membership_request`
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agents_owner_removal_of_its_owner_agent_is_only_a_request() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-owner-agent").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let (human, agent) = person_and_agent(&state, &tenant).await;
    let other = Keys::generate();
    publish_list(
        &state,
        &tenant,
        &sealed,
        now(),
        &[(&agent, "owner"), (&human, "member"), (&other, "member")],
    )
    .await;
    let channel = sealed.channel;
    let (roster_before, members_before, events_before, notices_before) = (
        roster(&state, &tenant, channel).await,
        member_rows(&state, &tenant, channel).await,
        events_in(&state, &tenant, channel).await,
        added_notices(&state, &tenant, channel).await,
    );
    let target = hex(&agent);
    let remove: &[&[&str]] = &[&["p", &target]];

    refused_with(
        send(&state, &tenant, &other, 9001, channel, remove)
            .await
            .map(drop),
        "not authorized",
    );
    pending(send(&state, &tenant, &human, 9001, channel, remove).await);

    assert_eq!(rows(&state, &tenant, channel).await, 1);
    assert_eq!(events_in(&state, &tenant, channel).await, events_before + 1);
    assert_eq!(roster(&state, &tenant, channel).await, roster_before);
    assert_eq!(member_rows(&state, &tenant, channel).await, members_before);
    assert_eq!(
        added_notices(&state, &tenant, channel).await,
        notices_before
    );
}

/// Make `keys` a community moderator: an owner or admin of the community,
/// who may resolve reports.
async fn make_moderator(state: &AppState, tenant: &TenantContext, keys: &Keys) {
    sqlx::query(
        "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'admin') \
         ON CONFLICT (community_id, pubkey) DO UPDATE SET role = 'admin'",
    )
    .bind(tenant.community().as_uuid())
    .bind(hex(keys))
    .execute(state.db.pool())
    .await
    .expect("make a moderator");
}

/// A community moderator may send a kind:9001 in an authority channel without
/// a role in it, and it is stored pending like any other:
///
/// - with no role at all, in a private channel too (the membership gate lets
///   it through), and naming a member;
/// - naming an owner, which a member's removal is refused for: the role checks
///   are skipped, also for a moderator who is a member of the channel;
/// - a removal of people already off the list is still answered and dropped.
///
/// Someone who is not a moderator is refused as before: a stranger in a
/// private channel, a stranger in an open one, a plain community member, and
/// a channel member who names an owner. Nothing is applied.
/// Mutation: drop the gate's moderator arm in `ingest_event_in_mode`, or make
/// `decide` ignore `removal.moderator` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_moderator_may_request_a_removal_without_a_role() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-moderator").await;
    let private = authority_channel(&state, &tenant, &[&["visibility", "private"]]).await;
    let open = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let (owner, member, moderator, listed_moderator, stranger, plain, gone) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    make_moderator(&state, &tenant, &moderator).await;
    make_moderator(&state, &tenant, &listed_moderator).await;
    sqlx::query("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(tenant.community().as_uuid())
        .bind(hex(&plain))
        .execute(state.db.pool())
        .await
        .expect("a plain community member");
    for sealed in [&private, &open] {
        publish_list(
            &state,
            &tenant,
            sealed,
            now(),
            &[
                (&owner, "owner"),
                (&member, "member"),
                (&listed_moderator, "member"),
            ],
        )
        .await;
    }
    let (channel, roster_before, members_before) = (
        private.channel,
        roster(&state, &tenant, private.channel).await,
        member_rows(&state, &tenant, private.channel).await,
    );

    // The moderator has no role, and the channel is private.
    pending(
        send(
            &state,
            &tenant,
            &moderator,
            9001,
            channel,
            &[&["p", &hex(&member)]],
        )
        .await,
    );
    assert_eq!(rows(&state, &tenant, channel).await, 1);
    // It may name an owner: the authority decides.
    pending(
        send(
            &state,
            &tenant,
            &moderator,
            9001,
            channel,
            &[&["p", &hex(&owner)]],
        )
        .await,
    );
    // A moderator who is a member skips the same checks, and so can name
    // an owner and a member in one request.
    let both: [&[&str]; 2] = [&["p", &hex(&owner)], &["p", &hex(&member)]];
    pending(send(&state, &tenant, &listed_moderator, 9001, channel, &both).await);
    assert_eq!(rows(&state, &tenant, channel).await, 3);
    // Everyone it names is already off the list: answered, not stored.
    let events = events_in(&state, &tenant, channel).await;
    let result = send(
        &state,
        &tenant,
        &moderator,
        9001,
        channel,
        &[&["p", &hex(&gone)]],
    )
    .await;
    assert_eq!(result.as_deref(), Ok(""), "answered, not stored");
    assert_eq!(rows(&state, &tenant, channel).await, 3);
    assert_eq!(events_in(&state, &tenant, channel).await, events);
    // The open channel takes it as well.
    pending(
        send(
            &state,
            &tenant,
            &moderator,
            9001,
            open.channel,
            &[&["p", &hex(&owner)]],
        )
        .await,
    );

    // Nothing is applied.
    assert_eq!(roster(&state, &tenant, channel).await, roster_before);
    assert_eq!(member_rows(&state, &tenant, channel).await, members_before);

    // Everyone else is refused as before, and nothing more is stored.
    let named: [&[&str]; 1] = [&["p", &hex(&member)]];
    refused_with(
        send(&state, &tenant, &stranger, 9001, channel, &named)
            .await
            .map(drop),
        "not a channel member",
    );
    refused_with(
        send(&state, &tenant, &plain, 9001, channel, &named)
            .await
            .map(drop),
        "not a channel member",
    );
    let result = send(&state, &tenant, &stranger, 9001, open.channel, &named).await;
    assert!(result.is_err(), "no role, not a moderator: {result:?}");
    let result = send(&state, &tenant, &plain, 9001, open.channel, &named).await;
    assert!(result.is_err(), "a plain community member: {result:?}");
    let result = send(
        &state,
        &tenant,
        &member,
        9001,
        channel,
        &[&["p", &hex(&owner)]],
    )
    .await;
    assert!(result.is_err(), "a member naming an owner: {result:?}");
    assert_eq!(rows(&state, &tenant, channel).await, 3);
    assert_eq!(rows(&state, &tenant, open.channel).await, 1);
}

/// A moderator's removal request is read by the moderator in a private
/// channel it can't otherwise read, with the authority's decision that
/// settles it, over REQ, COUNT and the bridge. A stranger reads neither.
/// Mutation: drop the own-request arm or the decision arm in
/// `push_request_arms` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_moderator_reads_its_request_and_the_decision_in_a_private_channel() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-moderator-reads").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "private"]]).await;
    let (owner, member, moderator, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    make_moderator(&state, &tenant, &moderator).await;
    publish_list(
        &state,
        &tenant,
        &sealed,
        now(),
        &[(&owner, "owner"), (&member, "member")],
    )
    .await;
    let channel = Some(sealed.channel);
    let request = signed(&moderator, 9001, sealed.channel, &[&["p", &hex(&member)]]);
    pending(publish_message(&state, &tenant, &moderator, request.clone()).await);

    for channel in [channel, None] {
        let label = |who: &str| format!("{who} (#h: {})", channel.is_some());
        assert_reads(
            &state,
            &tenant,
            &moderator,
            &label("the moderator, pending"),
            filter(channel, &[9001, 9023]),
            ids(&[&request]),
        )
        .await;
        assert_reads(
            &state,
            &tenant,
            &stranger,
            &label("a stranger"),
            filter(None, &[9001, 9023]),
            Vec::new(),
        )
        .await;
    }
    let decision = decide(&state, &tenant, &sealed, &request, &[&member]).await;
    for channel in [channel, None] {
        let label = |who: &str| format!("{who} (#h: {})", channel.is_some());
        assert_reads(
            &state,
            &tenant,
            &moderator,
            &label("the moderator, decided"),
            filter(channel, &[9001, 9023]),
            ids(&[&request, &decision]),
        )
        .await;
        assert_reads(
            &state,
            &tenant,
            &member,
            &label("a member, as in any channel"),
            filter(channel, &[9001, 9023]),
            ids(&[&request, &decision]),
        )
        .await;
    }
}

/// A moderator can't remove anyone directly in an authority channel: a report
/// resolved with `kick`, by the moderator, is refused before it is claimed
/// (the report stays open and the member stays), and a kind:9044 the
/// moderator sends with the same action settles the report without changing
/// the channel's members.
/// Mutation: drop the guard from `resolve_report_with_enforcement` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_moderator_cannot_kick_through_a_report_in_an_authority_channel() {
    use crate::handlers::report_resolution::{resolve_report_with_enforcement, ResolutionError};

    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-moderator-kick").await;
    let sealed = authority_channel(&state, &tenant, &[]).await;
    let (owner, member, moderator) = (Keys::generate(), Keys::generate(), Keys::generate());
    make_moderator(&state, &tenant, &moderator).await;
    publish_list(
        &state,
        &tenant,
        &sealed,
        now(),
        &[(&owner, "owner"), (&member, "member")],
    )
    .await;
    let members_before = member_rows(&state, &tenant, sealed.channel).await;
    let roster_before = roster(&state, &tenant, sealed.channel).await;
    let target = member.public_key().to_bytes().to_vec();
    let mut reports = Vec::new();
    for _ in 0..2 {
        let event_id = Uuid::new_v4().as_bytes().repeat(2);
        let report: Uuid = sqlx::query_scalar(
            "INSERT INTO moderation_reports (community_id, report_event_id, reporter_pubkey, \
             target_kind, target_pubkey, channel_id, report_type) \
             VALUES ($1, $2, $3, 'pubkey', $4, $5, 'harassment') RETURNING id",
        )
        .bind(tenant.community().as_uuid())
        .bind(&event_id)
        .bind(vec![0u8; 32])
        .bind(&target)
        .bind(sealed.channel)
        .fetch_one(state.db.pool())
        .await
        .expect("insert report");
        reports.push((report, event_id));
    }

    // The enforcing path.
    let detail = state
        .db
        .admin_get_report(buzz_db::Scope::Fleet, reports[0].0)
        .await
        .expect("load report")
        .expect("report exists");
    let result = resolve_report_with_enforcement(
        &state,
        &tenant,
        &detail,
        "kick",
        None,
        None,
        Uuid::new_v4(),
        moderator.public_key().to_bytes().as_slice(),
        "admin",
        "community",
    )
    .await;
    assert!(
        matches!(&result, Err(ResolutionError::InvalidAction(m)) if m == buzz_core::membership_authority::MEMBERSHIP_SET_BY_AUTHORITY),
        "{result:?}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
        .bind(reports[0].0)
        .fetch_one(state.db.pool())
        .await
        .expect("report status");
    assert_eq!(status, "open");

    // A kind:9044 settles the report and removes no one.
    let report_tag = hex::encode(&reports[1].1);
    let resolve = nostr::EventBuilder::new(nostr::Kind::Custom(9044), "")
        .tags(
            [
                ["report", report_tag.as_str()],
                ["status", "resolved"],
                ["action", "kick"],
            ]
            .map(|tag| nostr::Tag::parse(tag).expect("tag")),
        )
        .sign_with_keys(&moderator)
        .expect("sign");
    publish_message(&state, &tenant, &moderator, resolve)
        .await
        .expect("the report is settled");
    let status: String = sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
        .bind(reports[1].0)
        .fetch_one(state.db.pool())
        .await
        .expect("report status");
    assert_eq!(status, "resolved");
    assert_eq!(
        member_rows(&state, &tenant, sealed.channel).await,
        members_before
    );
    assert_eq!(roster(&state, &tenant, sealed.channel).await, roster_before);
    let bans: i64 =
        sqlx::query_scalar("SELECT count(*) FROM community_bans WHERE community_id = $1")
            .bind(tenant.community().as_uuid())
            .fetch_one(state.db.pool())
            .await
            .expect("count bans");
    assert_eq!(bans, 0);
}

/// How many moderator lookups requests in `tenant` have made so far.
fn lookups(tenant: &TenantContext) -> usize {
    super::membership_request::MODERATOR_LOOKUPS
        .lock()
        .expect("lookup counter")
        .as_ref()
        .and_then(|counts| counts.get(&tenant.community()).copied())
        .unwrap_or(0)
}

/// The moderator lookup reads the community's roster, so it is made only
/// when the ordinary checks would refuse a removal, and once: a removal the
/// ordinary checks allow, and every other kind of request, make none, and a
/// refusal that the gate and the store would both ask about asks once.
/// Mutation: drop `refused &&` from the lookup in `store`, or let the gate
/// pass its answer on no further (`moderator: None` to `store`) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_moderator_lookup_is_made_only_when_the_ordinary_checks_refuse() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-moderator-cost").await;
    let private = authority_channel(&state, &tenant, &[&["visibility", "private"]]).await;
    let open = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let (owner, member, moderator, newcomer) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    make_moderator(&state, &tenant, &moderator).await;
    for sealed in [&private, &open] {
        publish_list(
            &state,
            &tenant,
            sealed,
            now(),
            &[(&owner, "owner"), (&member, "member")],
        )
        .await;
    }
    let target: [&[&str]; 1] = [&["p", &hex(&member)]];

    // Allowed by the ordinary checks: an owner's removal, a put, a leave.
    pending(send(&state, &tenant, &owner, 9001, private.channel, &target).await);
    pending(
        send(
            &state,
            &tenant,
            &owner,
            9000,
            private.channel,
            &[&["p", &hex(&newcomer)]],
        )
        .await,
    );
    pending(send(&state, &tenant, &member, 9022, private.channel, &[]).await);
    assert_eq!(lookups(&tenant), 0);

    // Refused: a member naming an owner asks once, and is refused.
    let named_owner: [&[&str]; 1] = [&["p", &hex(&owner)]];
    let result = send(
        &state,
        &tenant,
        &member,
        9001,
        private.channel,
        &named_owner,
    )
    .await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(lookups(&tenant), 1);

    // A moderator with no role asks once, at the gate, in a private channel,
    // and once, in the store, in an open one.
    pending(send(&state, &tenant, &moderator, 9001, private.channel, &target).await);
    assert_eq!(lookups(&tenant), 2);
    pending(send(&state, &tenant, &moderator, 9001, open.channel, &target).await);
    assert_eq!(lookups(&tenant), 3);
}
