//! Postgres-backed tests for who reads a channel's membership requests and
//! decisions (NIP-MA) over REQ, COUNT and the HTTP bridge. Requests are
//! stored directly, as the relay will store them. The readers are the
//! authority, who is not a member, a requester, a person a decision names,
//! and a member: each reads what the spec gives it and no more.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{Event, Keys};
use uuid::Uuid;

use super::authority_metadata_postgres_tests::{count, http_read};
use super::group_state_postgres_tests::{community, state, test_conn};
use super::membership_authority_list_postgres_tests::{
    list_signed, naming, publish, sealed, Sealed,
};
use super::membership_authority_postgres_tests::with_flag;
use super::membership_request_postgres_tests::{decide, plant_owner, plant_request};
use crate::state::AppState;

/// What one REQ answered: the ids it served, or the reason it was closed.
async fn req(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
) -> Result<Vec<String>, String> {
    let (conn, mut frames) = test_conn(tenant, reader);
    let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
    crate::handlers::req::handle_req("r".into(), vec![filter], vec![None], conn, state.clone())
        .await;
    let mut ids = Vec::new();
    while let Ok(frame) = frames.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("relay frame");
        match message[0].as_str() {
            Some("EVENT") => ids.push(message[2]["id"].as_str().expect("id").to_owned()),
            Some("EOSE") => {
                ids.sort();
                return Ok(ids);
            }
            Some("CLOSED") => return Err(message[2].as_str().unwrap_or_default().to_owned()),
            other => panic!("unexpected frame {other:?}: {text}"),
        }
    }
    panic!("no EOSE; events so far: {ids:?}");
}

pub(super) fn ids(events: &[&Event]) -> Vec<String> {
    let mut ids: Vec<String> = events.iter().map(|event| event.id.to_hex()).collect();
    ids.sort();
    ids
}

/// Every way to read: REQ, COUNT and the bridge's `/query` and `/count`, for
/// `filter`. All four must agree on `expected`, so COUNT counts exactly what
/// the read returns, and the bridge is no wider or narrower.
pub(super) async fn assert_reads(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    who: &Keys,
    label: &str,
    filter: serde_json::Value,
    expected: Vec<String>,
) {
    let served = req(state, tenant, who, filter.clone()).await;
    assert_eq!(served, Ok(expected.clone()), "{label}: REQ");
    assert_eq!(
        count(state, tenant, who, filter.clone()).await,
        expected.len() as u64,
        "{label}: COUNT"
    );
    let (bridge, bridge_count) = http_read(state, tenant, who, filter).await;
    assert_eq!(bridge, expected, "{label}: /query");
    assert_eq!(bridge_count, expected.len() as u64, "{label}: /count");
}

struct World {
    state: Arc<AppState>,
    tenant: TenantContext,
    sealed: Sealed,
}

async fn world(name: &str) -> World {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, name).await;
    let sealed = sealed(&state, &tenant).await;
    World {
        state,
        tenant,
        sealed,
    }
}

const REQUEST_KINDS: [u16; 4] = [9000, 9001, 9021, 9022];

pub(super) fn filter(channel: Option<Uuid>, kinds: &[u16]) -> serde_json::Value {
    match channel {
        Some(channel) => serde_json::json!({"kinds": kinds, "#h": [channel.to_string()]}),
        None => serde_json::json!({"kinds": kinds}),
    }
}

/// In a private channel with an authority, with requests stored for it:
///
/// - the authority (no member) reads the requests that are still pending, of
///   every kind and from everyone, and none that is decided;
/// - a requester reads its own requests, pending or decided, and the decision
///   that settled them; nobody else's;
/// - a person a decision names reads it, and the requests of nobody else;
/// - a member reads everything the channel holds, as in any channel;
/// - a stranger reads nothing, and a filter with other kinds gains no more.
///
/// The reads with and without `#h` agree.
/// Mutation: drop the pending arm, the own-request arm, or the decision arm in
/// `push_request_arms`, or the authority half of `request_read_channels` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_people_a_request_concerns_read_it_and_nobody_else_does() {
    let w = world("request-reads").await;
    let (state, tenant, sealed) = (&w.state, &w.tenant, &w.sealed);
    let [joiner, leaver, putter, bystander, stranger, member, asker, target] =
        std::array::from_fn(|_| Keys::generate());
    plant_owner(state, tenant, sealed.channel, &member).await;
    let join = plant_request(state, tenant, sealed.channel, &joiner, 9021).await;
    let leave = plant_request(state, tenant, sealed.channel, &leaver, 9022).await;
    let put = plant_request(state, tenant, sealed.channel, &putter, 9000).await;
    let settled = decide(state, tenant, sealed, &leave, &[&bystander]).await;
    // A decided put names the person it asked about, not the person who
    // asked: the requester reads it as the author of the request it settled.
    let put_done = plant_request(state, tenant, sealed.channel, &asker, 9000).await;
    let put_settled = decide(state, tenant, sealed, &put_done, &[&target]).await;
    let ch = Some(sealed.channel);

    for channel in [ch, None] {
        let label = |who: &str| format!("{who} (#h: {})", channel.is_some());
        // The authority: the pending ones only.
        assert_reads(
            state,
            tenant,
            &sealed.authority,
            &label("authority"),
            filter(channel, &REQUEST_KINDS),
            ids(&[&join, &put]),
        )
        .await;
        // A requester: its own, and the decision on it.
        assert_reads(
            state,
            tenant,
            &leaver,
            &label("a requester with a decided request"),
            filter(channel, &[9022, 9023]),
            ids(&[&leave, &settled]),
        )
        .await;
        assert_reads(
            state,
            tenant,
            &joiner,
            &label("a requester with a pending request"),
            filter(channel, &REQUEST_KINDS),
            ids(&[&join]),
        )
        .await;
        assert_reads(
            state,
            tenant,
            &asker,
            &label("the requester of a decided put"),
            filter(channel, &[9000, 9023]),
            ids(&[&put_done, &put_settled]),
        )
        .await;
        // A person the decision names, who asked for nothing.
        assert_reads(
            state,
            tenant,
            &bystander,
            &label("a person a decision names"),
            filter(channel, &[9000, 9001, 9021, 9022, 9023]),
            ids(&[&settled]),
        )
        .await;
        // A member reads all of it, as in any channel.
        assert_reads(
            state,
            tenant,
            &member,
            &label("a member"),
            filter(channel, &[9000, 9001, 9021, 9022, 9023]),
            ids(&[&join, &leave, &put, &settled, &put_done, &put_settled]),
        )
        .await;
    }
    // A stranger reads nothing: closed when it names the channel, empty when
    // it doesn't.
    assert!(req(state, tenant, &stranger, filter(ch, &REQUEST_KINDS))
        .await
        .is_err());
    assert_reads(
        state,
        tenant,
        &stranger,
        "a stranger",
        filter(None, &REQUEST_KINDS),
        Vec::new(),
    )
    .await;
}

/// A filter that asks for other kinds as well gets only the request rows
/// from a channel its reader may not read: no message, and no other admin
/// command, comes through the arms.
/// Mutation: drop the kind test from an arm of `push_request_arms`, or let
/// `grant_request_reads` keep `channel_id` for a channel outside the scope
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_request_arms_open_only_the_request_kinds() {
    let w = world("request-reads-kinds").await;
    let (state, tenant, sealed) = (&w.state, &w.tenant, &w.sealed);
    let joiner = Keys::generate();
    let owner = Keys::generate();
    plant_owner(state, tenant, sealed.channel, &owner).await;
    let join = plant_request(state, tenant, sealed.channel, &joiner, 9021).await;
    // A message and another admin command in the channel, which neither the
    // authority nor the joiner reads.
    let message = super::membership_request_postgres_tests::signed(&owner, 9, sealed.channel, &[]);
    super::membership_request_postgres_tests::store(state, tenant, sealed.channel, &message).await;
    let edit = super::membership_request_postgres_tests::signed(&owner, 9002, sealed.channel, &[]);
    super::membership_request_postgres_tests::store(state, tenant, sealed.channel, &edit).await;
    let ch = Some(sealed.channel);
    for who in [&sealed.authority, &joiner] {
        assert_reads(
            state,
            tenant,
            who,
            "mixed kinds",
            filter(ch, &[9, 9002, 9021]),
            ids(&[&join]),
        )
        .await;
    }
    // Without a request kind the channel stays closed to them.
    for who in [&sealed.authority, &joiner] {
        assert!(req(state, tenant, who, filter(ch, &[9, 9002]))
            .await
            .is_err());
    }
}

/// What a live subscription is sent when `event` is fanned out as the relay
/// fans out a stored event.
async fn fan_out(w: &World, event: &Event) {
    let stored = buzz_core::StoredEvent::new(event.clone(), Some(w.sealed.channel));
    let kind = u32::from(event.kind.as_u16());
    super::event::deliver_persistent_event(
        &w.tenant,
        &w.state,
        &stored,
        kind,
        &event.pubkey.to_hex(),
    )
    .await;
}

/// Live delivery follows the same rule as the history: a request goes to its
/// author and, while it is pending, to the authority; a decision goes to the
/// people it names and to the request's author. A stranger subscribed to the
/// same kinds is sent neither, and one that names the channel is refused.
/// Mutation: drop the request arm of `check_channel_fanout_access`, or its
/// pending test, or the decision readers → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn requests_and_decisions_are_delivered_live_to_the_people_they_concern() {
    use super::authority_metadata_postgres_tests::live_reader;
    use super::membership_authority_list_postgres_tests::live_frames;
    let w = world("request-live").await;
    let (state, tenant, sealed) = (&w.state, &w.tenant, &w.sealed);
    let [joiner, bystander, stranger] = std::array::from_fn(|_| Keys::generate());
    // The bystander has asked for something of its own, which is what lets it
    // name the channel in a subscription at all.
    let own = plant_request(state, tenant, sealed.channel, &bystander, 9022).await;
    let join = plant_request(state, tenant, sealed.channel, &joiner, 9021).await;
    let kinds = [9000, 9001, 9021, 9022, 9023];
    let named = filter(Some(sealed.channel), &kinds);
    let mut authority = live_reader(state, tenant, &sealed.authority, named.clone()).await;
    let mut asker = live_reader(state, tenant, &joiner, named.clone()).await;
    let mut named_person = live_reader(state, tenant, &bystander, named.clone()).await;
    let mut outsider = live_reader(state, tenant, &stranger, filter(None, &kinds)).await;

    fan_out(&w, &join).await;
    let id = |event: &Event| ("EVENT".to_owned(), event.id.to_hex());
    assert_eq!(
        live_frames(&mut authority).await,
        vec![id(&join)],
        "authority"
    );
    assert_eq!(live_frames(&mut asker).await, vec![id(&join)], "its author");
    assert!(
        live_frames(&mut named_person).await.is_empty(),
        "someone else's request"
    );
    let _ = &own;
    assert!(live_frames(&mut outsider).await.is_empty());

    let settled = decide(state, tenant, sealed, &join, &[&bystander]).await;
    fan_out(&w, &settled).await;
    assert_eq!(
        live_frames(&mut asker).await,
        vec![id(&settled)],
        "the requester"
    );
    assert_eq!(
        live_frames(&mut named_person).await,
        vec![id(&settled)],
        "a named person"
    );
    // The authority signed this decision about someone else's request: the
    // history gives it back, so the live subscription is sent it too.
    assert_eq!(
        live_frames(&mut authority).await,
        vec![id(&settled)],
        "a decision it signed"
    );
    assert!(live_frames(&mut outsider).await.is_empty());

    // Once decided, a request is no longer the authority's to be sent.
    fan_out(&w, &join).await;
    assert!(
        live_frames(&mut authority).await.is_empty(),
        "decided, not pending"
    );
    assert_eq!(
        live_frames(&mut asker).await,
        vec![id(&join)],
        "its author, still"
    );

    // After a handoff the old key is no one's authority: it is sent neither a
    // decision it signed before nor a request that is pending.
    let successor = Keys::generate();
    hand_off(&w, &successor).await;
    let later = plant_request(state, tenant, sealed.channel, &Keys::generate(), 9021).await;
    fan_out(&w, &settled).await;
    fan_out(&w, &later).await;
    assert!(
        live_frames(&mut authority).await.is_empty(),
        "the old authority"
    );
}

/// Make `successor` the channel's membership authority, as a handoff does.
async fn hand_off(w: &World, successor: &Keys) {
    sqlx::query(
        "UPDATE channels SET membership_authority = $3 WHERE community_id = $1 AND id = $2",
    )
    .bind(w.tenant.community().as_uuid())
    .bind(w.sealed.channel)
    .bind(successor.public_key().to_bytes().as_slice())
    .execute(w.state.db.pool())
    .await
    .expect("hand off");
}

type Live = tokio::sync::mpsc::Receiver<axum::extract::ws::Message>;

/// A live subscription of each of `readers` to the request kinds and the
/// decision of the channel, naming the channel as a live subscription must. A
/// reader the relay refuses the channel to holds a closed subscription, which
/// is sent nothing.
async fn subscribe(w: &World, kind: u16, readers: &[&Keys]) -> Vec<Live> {
    let named = filter(Some(w.sealed.channel), &[kind, 9023]);
    let mut subscriptions = Vec::new();
    for reader in readers {
        subscriptions.push(
            super::authority_metadata_postgres_tests::live_reader(
                &w.state,
                &w.tenant,
                reader,
                named.clone(),
            )
            .await,
        );
    }
    subscriptions
}

/// Fan `event` out, and for each of `readers` (`subscriptions` in order) say
/// whether it was sent live and whether the history read of the same kinds
/// returns it.
async fn live_and_history(
    w: &World,
    event: &Event,
    readers: &[&Keys],
    subscriptions: &mut [Live],
) -> Vec<(bool, bool)> {
    use super::membership_authority_list_postgres_tests::live_frames;
    fan_out(w, event).await;
    let id = event.id.to_hex();
    let kinds = [event.kind.as_u16(), 9023];
    let mut answers = Vec::new();
    for (reader, subscription) in readers.iter().zip(subscriptions.iter_mut()) {
        let live = live_frames(subscription)
            .await
            .iter()
            .any(|(verb, got)| verb == "EVENT" && *got == id);
        let history = req(&w.state, &w.tenant, reader, filter(None, &kinds))
            .await
            .expect("history")
            .contains(&id);
        answers.push((live, history));
    }
    answers
}

/// Live delivery and the history are one rule, for each of the request kinds
/// and the decision. The readers are the request's author, the authority, a
/// person the decision names, a stranger and, after a handoff, the new
/// authority: each answer is what the spec gives that reader, and the live and
/// history answers are the same.
/// Mutation: drop the signing authority's half of the live check for a
/// decision, or keep the old authority in the live rule after a handoff
/// (the pending half or the signer's) → RED for every kind.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn live_and_history_agree_on_who_reads_each_request_kind() {
    for kind in [9021u16, 9022, 9000, 9001] {
        let w = world(&format!("request-agree-{kind}")).await;
        let (state, tenant, sealed) = (&w.state, &w.tenant, &w.sealed);
        let [author, target, stranger, successor] = std::array::from_fn(|_| Keys::generate());
        let authority = &sealed.authority;
        let check = |stage: &str, got: Vec<(bool, bool)>, expected: [bool; 5]| {
            for (i, ((live, history), expected)) in got.into_iter().zip(expected).enumerate() {
                assert_eq!(history, expected, "{kind} {stage}, reader {i}: history");
                assert_eq!(live, expected, "{kind} {stage}, reader {i}: live");
            }
        };
        // author, authority, a person named, a stranger, the successor
        let readers = [&author, authority, &target, &stranger, &successor];

        // Pending: its author and the authority read it.
        let request = plant_request(state, tenant, sealed.channel, &author, kind).await;
        let mut subscriptions = subscribe(&w, kind, &readers).await;
        let got = live_and_history(&w, &request, &readers, &mut subscriptions).await;
        check("pending", got, [true, true, false, false, false]);

        // Decided: the authority's turn is over, the author's is not; the
        // decision goes to the author, the person it names and the authority
        // that signed it.
        let decision = decide(state, tenant, sealed, &request, &[&target]).await;
        let mut subscriptions = subscribe(&w, kind, &readers).await;
        let got = live_and_history(&w, &request, &readers, &mut subscriptions).await;
        check("decided", got, [true, false, false, false, false]);
        let got = live_and_history(&w, &decision, &readers, &mut subscriptions).await;
        check("its decision", got, [true, true, true, false, false]);

        // After a handoff the old key reads neither a pending request nor the
        // decision it signed; the new authority reads the pending request and
        // not a decision it did not sign. The subscriptions are the ones made
        // before it, the new authority's apart.
        hand_off(&w, &successor).await;
        let later = plant_request(state, tenant, sealed.channel, &author, kind).await;
        subscriptions.pop();
        subscriptions.extend(subscribe(&w, kind, &[&successor]).await);
        let got = live_and_history(&w, &later, &readers, &mut subscriptions).await;
        check(
            "pending after a handoff",
            got,
            [true, false, false, false, true],
        );
        let got = live_and_history(&w, &decision, &readers, &mut subscriptions).await;
        check(
            "its decision after a handoff",
            got,
            [true, false, true, false, false],
        );
    }
}

/// The channel's current authority reads the requests of an open channel it is a
/// member of as pending ones and its own only (NIP-MA): a request already
/// decided, or withdrawn, is not returned to it, however it asks (a page, a
/// COUNT, `#h` or not, a fetch by `ids`), and not sent to it live. Another member
/// of the same channel reads the whole history, and so does the authority's own
/// decided request to itself. A decision (kind:9023) is unchanged. After a
/// handoff the rule follows the channel's new authority, and the old key, if it
/// is a member, reads as any member.
/// Mutation: drop `push_authority_pending_only` from either query builder, or
/// the authority gate in `check_channel_fanout_access` → the decided request
/// reaches the authority (RED); apply the rule to every member → the member's
/// history is cut (RED); read the authority as of the cache, not the channel row
/// → the handoff rows are RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_current_authority_reads_only_pending_requests_and_its_own() {
    use super::authority_metadata_postgres_tests::live_reader;
    use super::membership_authority_list_postgres_tests::{live_frames, now};
    use super::membership_request_store_postgres_tests::{authority_channel, publish_list};
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-authority-pending-only").await;
    let sealed = authority_channel(&state, &tenant, &[&["visibility", "open"]]).await;
    let [member, joiner, other, successor] = std::array::from_fn(|_| Keys::generate());
    publish_list(
        &state,
        &tenant,
        &sealed,
        now() - 100,
        &[(&sealed.authority, "owner"), (&member, "member")],
    )
    .await;
    let w = World {
        state: state.clone(),
        tenant: tenant.clone(),
        sealed,
    };
    let (state, tenant, sealed) = (&w.state, &w.tenant, &w.sealed);
    let authority = &sealed.authority;
    let channel = sealed.channel;
    // A pending request, a decided one, and a request of the authority's own,
    // pending and then decided.
    let pending = plant_request(state, tenant, channel, &joiner, 9021).await;
    let decided = plant_request(state, tenant, channel, &other, 9021).await;
    let decision = decide(state, tenant, sealed, &decided, &[]).await;
    let own = plant_request(state, tenant, channel, authority, 9000).await;
    let own_decision = decide(state, tenant, sealed, &own, &[&member]).await;

    for named in [Some(channel), None] {
        let by = |who: &str| format!("{who} (#h: {})", named.is_some());
        assert_reads(
            state,
            tenant,
            authority,
            &by("the authority"),
            filter(named, &REQUEST_KINDS),
            ids(&[&pending, &own]),
        )
        .await;
        assert_reads(
            state,
            tenant,
            &member,
            &by("a member"),
            filter(named, &REQUEST_KINDS),
            ids(&[&pending, &decided, &own]),
        )
        .await;
    }
    // Decisions are as before.
    assert_reads(
        state,
        tenant,
        authority,
        "the authority's decisions",
        filter(Some(channel), &[9023]),
        ids(&[&decision, &own_decision]),
    )
    .await;
    // A fetch by id goes through the same rule: no bypass.
    let by_id = |event: &Event| serde_json::json!({"ids": [event.id.to_hex()]});
    for (event, who, seen, label) in [
        (
            &decided,
            authority,
            false,
            "the authority, a decided request by id",
        ),
        (
            &pending,
            authority,
            true,
            "the authority, a pending request by id",
        ),
        (
            &own,
            authority,
            true,
            "the authority, its own decided request by id",
        ),
        (&decided, &member, true, "a member, a decided request by id"),
    ] {
        assert_reads(
            state,
            tenant,
            who,
            label,
            by_id(event),
            if seen { ids(&[event]) } else { Vec::new() },
        )
        .await;
    }

    // Live: the same rule. The authority is sent the pending request and its own
    // decided one, not the decided other's; the member is sent all three.
    let named = filter(Some(channel), &[9000, 9001, 9021, 9022, 9023]);
    let mut authority_live = live_reader(state, tenant, authority, named.clone()).await;
    let mut member_live = live_reader(state, tenant, &member, named.clone()).await;
    let id = |event: &Event| ("EVENT".to_owned(), event.id.to_hex());
    for (event, to_authority) in [(&pending, true), (&decided, false), (&own, true)] {
        fan_out(&w, event).await;
        assert_eq!(
            live_frames(&mut authority_live).await,
            if to_authority {
                vec![id(event)]
            } else {
                vec![]
            },
            "authority, live"
        );
        assert_eq!(
            live_frames(&mut member_live).await,
            vec![id(event)],
            "member, live"
        );
    }
    fan_out(&w, &decision).await;
    assert_eq!(live_frames(&mut authority_live).await, vec![id(&decision)]);
    assert_eq!(live_frames(&mut member_live).await, vec![id(&decision)]);

    // A handoff moves the rule. The successor, a member, reads pending
    // requests and its own only; the old key, still a member, reads as one.
    plant_owner(state, tenant, channel, &successor).await;
    hand_off(&w, &successor).await;
    assert_reads(
        state,
        tenant,
        &successor,
        "the new authority",
        filter(Some(channel), &REQUEST_KINDS),
        ids(&[&pending]),
    )
    .await;
    assert_reads(
        state,
        tenant,
        authority,
        "the old authority, a member now",
        filter(Some(channel), &REQUEST_KINDS),
        ids(&[&pending, &decided, &own]),
    )
    .await;
    assert_reads(
        state,
        tenant,
        authority,
        "the old authority, by id",
        by_id(&decided),
        ids(&[&decided]),
    )
    .await;
    fan_out(&w, &decided).await;
    assert_eq!(
        live_frames(&mut authority_live).await,
        vec![id(&decided)],
        "old authority, live"
    );
}

/// A channel the authority handed back to the relay drops its pending requests
/// and keeps the rest: the requests the authority decided and their decisions
/// stay readable to the people they concern, as before. The pending request is
/// gone for everyone, and the old authority reads nothing of the channel.
/// Mutation: keep `membership_authority IS NOT NULL` in the second half of
/// `REQUEST_READ_CHANNELS_SQL` → the requester and the named person read
/// nothing, RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_handed_back_keeps_the_readers_of_decided_requests() {
    let w = world("request-reads-after-none").await;
    let (state, tenant, sealed) = (&w.state, &w.tenant, &w.sealed);
    let [joiner, leaver, bystander, stranger, member] = std::array::from_fn(|_| Keys::generate());
    plant_owner(state, tenant, sealed.channel, &member).await;
    let join = plant_request(state, tenant, sealed.channel, &joiner, 9021).await;
    let leave = plant_request(state, tenant, sealed.channel, &leaver, 9022).await;
    let settled = decide(state, tenant, sealed, &leave, &[&bystander]).await;
    assert!(super::membership_request_postgres_tests::live(state, tenant, &join).await);

    let t = super::membership_authority_list_postgres_tests::now();
    let handoff = list_signed(
        tenant,
        sealed,
        &sealed.authority,
        t - 60,
        &[(&member.public_key().to_hex(), "owner")],
        naming("none"),
    );
    publish(state, tenant, &sealed.authority, handoff)
        .await
        .expect("handoff to none");
    assert!(
        !super::membership_request_postgres_tests::live(state, tenant, &join).await,
        "the pending request went with the authority"
    );

    let kinds = [9000, 9001, 9021, 9022, 9023];
    for channel in [Some(sealed.channel), None] {
        let f = filter(channel, &kinds);
        let label = |who: &str| format!("{who} (#h: {})", channel.is_some());
        assert_reads(
            state,
            tenant,
            &leaver,
            &label("requester"),
            f.clone(),
            ids(&[&leave, &settled]),
        )
        .await;
        assert_reads(
            state,
            tenant,
            &bystander,
            &label("named person"),
            f.clone(),
            ids(&[&settled]),
        )
        .await;
        for (who, name) in [
            (&joiner, "withdrawn requester"),
            (&stranger, "stranger"),
            (&sealed.authority, "old authority"),
        ] {
            if channel.is_some() {
                // Naming a channel one reads nothing of is refused.
                assert_eq!(
                    req(state, tenant, who, f.clone()).await,
                    Err("restricted: not a channel member".to_owned()),
                    "{}",
                    label(name)
                );
            } else {
                assert_reads(state, tenant, who, &label(name), f.clone(), vec![]).await;
            }
        }
    }
}

/// A decision outlives its request. After a handoff to `none`, the removal of
/// the last decided request of the channel by the two paths that take a request
/// out of the protocol (an operator's moderation, which soft-deletes the event,
/// and the requester's account deletion, which purges it) leaves the channel
/// with no request row and the kind:9023 decision in place; the people it names
/// keep reading it over REQ and HTTP, as NIP-MA says, and a key it does not
/// name still reads nothing. Each removal leaves the state `remove_request`
/// and the purge leave: the row deleted and the request event soft-deleted or
/// gone.
/// Mutation: make a channel eligible only while a request row remains (the old
/// `kept` pre-filter of `REQUEST_READ_CHANNELS_SQL`) → the named person reads
/// nothing on every path (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_decision_stays_readable_after_the_last_request_of_a_handed_back_channel_is_removed() {
    for removal in ["operator moderation", "account deletion"] {
        let w = world(&format!("request-reads-decision-only-{}", removal.len())).await;
        let (state, tenant, sealed) = (&w.state, &w.tenant, &w.sealed);
        let [leaver, bystander, stranger, member] = std::array::from_fn(|_| Keys::generate());
        plant_owner(state, tenant, sealed.channel, &member).await;
        let leave = plant_request(state, tenant, sealed.channel, &leaver, 9022).await;
        let settled = decide(state, tenant, sealed, &leave, &[&bystander]).await;
        let t = super::membership_authority_list_postgres_tests::now();
        let handoff = list_signed(
            tenant,
            sealed,
            &sealed.authority,
            t - 60,
            &[(&member.public_key().to_hex(), "owner")],
            naming("none"),
        );
        publish(state, tenant, &sealed.authority, handoff)
            .await
            .expect("handoff to none");

        // The last request goes: its row always, its event by the path's way.
        sqlx::query(
            "DELETE FROM membership_authority_requests \
             WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(tenant.community().as_uuid())
        .bind(sealed.channel)
        .execute(state.db.pool())
        .await
        .expect("remove the request row");
        let gone = if removal == "operator moderation" {
            "UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2"
        } else {
            "DELETE FROM events WHERE community_id = $1 AND id = $2"
        };
        sqlx::query(gone)
            .bind(tenant.community().as_uuid())
            .bind(leave.id.as_bytes().as_slice())
            .execute(state.db.pool())
            .await
            .expect("remove the request event");
        assert_eq!(
            super::membership_request_postgres_tests::rows(state, tenant, sealed.channel).await,
            0,
            "no request row is left: {removal}"
        );

        for channel in [Some(sealed.channel), None] {
            let f = filter(channel, &[9023]);
            let label = |who: &str| format!("{who} (#h: {}) after {removal}", channel.is_some());
            assert_reads(
                state,
                tenant,
                &bystander,
                &label("the named person"),
                f.clone(),
                ids(&[&settled]),
            )
            .await;
            if channel.is_some() {
                assert_eq!(
                    req(state, tenant, &stranger, f.clone()).await,
                    Err("restricted: not a channel member".to_owned()),
                    "{}",
                    label("a stranger")
                );
                let (bridge, bridge_count) = http_read(state, tenant, &stranger, f).await;
                assert_eq!(
                    (bridge, bridge_count),
                    (vec![], 0),
                    "{}",
                    label("a stranger")
                );
            } else {
                assert_reads(state, tenant, &stranger, &label("a stranger"), f, vec![]).await;
            }
        }
    }
}

/// A key that becomes a channel's authority while its subscription is open
/// hears that channel's requests without resubscribing: the subscription
/// named the channel, and the fan-out gate, not the scope the subscription
/// was granted when it opened, decides each event.
/// Mutation: grant a request-reading filter only the channels the reader
/// reads at REQ time (`reads_channel` in the live scope of `handle_req`) → the
/// request goes unheard, RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_new_authority_hears_requests_without_resubscribing() {
    use super::authority_metadata_postgres_tests::live_reader;
    use super::membership_authority_list_postgres_tests::{live_frames, now};
    let w = world("request-live-handoff").await;
    let (state, tenant, mine) = (&w.state, &w.tenant, &w.sealed);
    // The key already is the authority of `mine`, which is what lets its
    // subscription name channels at all; `theirs` is handed to it later.
    let theirs = sealed(state, tenant).await;
    let [joiner, member] = std::array::from_fn(|_| Keys::generate());
    plant_owner(state, tenant, theirs.channel, &member).await;
    let kinds = [9000, 9001, 9021, 9022];
    let named = serde_json::json!({
        "kinds": kinds,
        "#h": [mine.channel.to_string(), theirs.channel.to_string()],
    });
    let mut heard = live_reader(state, tenant, &mine.authority, named).await;

    let before = plant_request(state, tenant, theirs.channel, &joiner, 9021).await;
    super::membership_authority_postgres_tests::count_events(state, tenant, theirs.channel, 9021)
        .await;
    fan_out_to(&w, &before, theirs.channel).await;
    assert!(
        live_frames(&mut heard).await.is_empty(),
        "not the authority of that channel yet"
    );

    let t = now();
    let handoff = list_signed(
        tenant,
        &theirs,
        &theirs.authority,
        t - 60,
        &[(&member.public_key().to_hex(), "owner")],
        naming(&mine.authority.public_key().to_hex()),
    );
    publish(state, tenant, &theirs.authority, handoff)
        .await
        .expect("handoff");
    let after = plant_request(state, tenant, theirs.channel, &Keys::generate(), 9021).await;
    fan_out_to(&w, &after, theirs.channel).await;
    assert_eq!(
        live_frames(&mut heard).await,
        vec![("EVENT".to_owned(), after.id.to_hex())],
        "the new authority hears the new request"
    );
}

async fn fan_out_to(w: &World, event: &Event, channel: Uuid) {
    let stored = buzz_core::StoredEvent::new(event.clone(), Some(channel));
    let kind = u32::from(event.kind.as_u16());
    super::event::deliver_persistent_event(
        &w.tenant,
        &w.state,
        &stored,
        kind,
        &event.pubkey.to_hex(),
    )
    .await;
}

/// An authority of two private channels, A and B, outside both, asks for the
/// requests of A. Its grants are narrowed to the channels the filter names with
/// `#h`, so B's newer request neither takes the one page slot (`limit: 1`)
/// before the post-filter would drop it, nor counts: REQ, COUNT, `/query` and
/// `/count` all answer with A's request. Naming both channels reads both, and
/// naming none reads both too.
/// Mutation: pass every grant to the query (no `#h` narrowing in
/// `grant_request_reads`) → the one-slot REQ is empty and COUNT counts B (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_request_read_naming_one_channel_reads_that_channels_grant_only() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "request-reads-narrowed").await;
    let (creator, authority) = (Keys::generate(), Keys::generate());
    let mut channels = Vec::new();
    for _ in 0..2 {
        let channel = super::group_state_postgres_tests::create_channel(
            &state,
            &tenant,
            &creator,
            &[
                &["visibility", "private"],
                &["membership_authority", &authority.public_key().to_hex()],
            ],
        )
        .await;
        channels.push(channel);
    }
    let (a, b) = (channels[0], channels[1]);
    let first = plant_request(&state, &tenant, a, &Keys::generate(), 9021).await;
    // B's request is newer than A's, so it would take a one-row page.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let newer = plant_request(&state, &tenant, b, &Keys::generate(), 9021).await;
    let one_slot =
        |channels: &[Uuid]| serde_json::json!({"kinds": [9021], "#h": channels, "limit": 1});
    assert_reads(
        &state,
        &tenant,
        &authority,
        "A with one slot",
        one_slot(&[a]),
        ids(&[&first]),
    )
    .await;
    assert_reads(
        &state,
        &tenant,
        &authority,
        "B with one slot",
        one_slot(&[b]),
        ids(&[&newer]),
    )
    .await;
    assert_reads(
        &state,
        &tenant,
        &authority,
        "both named",
        serde_json::json!({"kinds": [9021], "#h": [a, b]}),
        ids(&[&first, &newer]),
    )
    .await;
    assert_reads(
        &state,
        &tenant,
        &authority,
        "none named",
        serde_json::json!({"kinds": [9021]}),
        ids(&[&first, &newer]),
    )
    .await;
}
