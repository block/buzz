//! Postgres-backed tests for relay-derived reaction recipients: a kind 7 is
//! indexed under its target's effective author, so `#p` reads find it
//! whether or not the reactor tagged that author.

use std::sync::Arc;

use buzz_core::TenantContext;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};

use super::group_state_postgres_tests::{
    community, create_channel, http_auth, req_event_ids, state, test_conn,
};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

/// Ingest an event that `keys` signs and return it.
async fn publish(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    kind: u16,
    content: &str,
    tags: &[&[&str]],
) -> Event {
    let tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).unwrap())
        .collect();
    let event = EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign");
    let result = ingest_event(state, tenant, event.clone(), http_auth(keys))
        .await
        .unwrap_or_else(|error| panic!("ingest kind:{kind}: {error:?}"));
    assert!(result.accepted, "kind:{kind} refused: {}", result.message);
    event
}

/// Run one WebSocket COUNT as `reader` and return the count.
async fn count(state: &Arc<AppState>, tenant: &TenantContext, reader: &Keys, filter: Value) -> u64 {
    let (conn, mut rx) = test_conn(tenant, reader);
    let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
    crate::handlers::count::handle_count("c".into(), vec![filter], conn, state.clone()).await;
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: Value = serde_json::from_str(&text).expect("relay frame");
        match message[0].as_str() {
            Some("COUNT") => return message[2]["count"].as_u64().expect("count"),
            other => panic!("unexpected frame {other:?}: {text}"),
        }
    }
    panic!("no COUNT reply");
}

/// The `event_mentions` pubkeys indexed for `event`.
async fn mention_pubkeys(state: &AppState, tenant: &TenantContext, event: &Event) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT pubkey_hex FROM event_mentions \
         WHERE community_id = $1 AND event_id = $2 ORDER BY pubkey_hex",
    )
    .bind(tenant.community().as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .fetch_all(state.db.pool())
    .await
    .expect("read mentions")
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

/// The `outcome` label of every derived-recipient counter increment, sorted.
fn derived_outcomes(recorder: &DebuggingRecorder) -> Vec<String> {
    let mut outcomes = Vec::new();
    for (key, _, _, value) in recorder.snapshotter().snapshot().into_vec() {
        let key = key.key();
        if key.name() != "buzz_relay_reaction_recipient_derived_total" {
            continue;
        }
        let outcome = key
            .labels()
            .find(|label| label.key() == "outcome")
            .map_or("-", |label| label.value())
            .to_owned();
        let DebugValue::Counter(count) = value else {
            panic!("not a counter: {key:?}");
        };
        outcomes.extend(std::iter::repeat_n(outcome, count as usize));
    }
    outcomes.sort();
    outcomes
}

/// Store a kind 9 in `channel_id` signed by the relay key, as REST and
/// workflow messages are, with `tags` after the `h` tag.
async fn store_relay_signed(
    state: &AppState,
    tenant: &TenantContext,
    channel_id: uuid::Uuid,
    tags: &[&[&str]],
) -> Event {
    let channel = channel_id.to_string();
    let mut all_tags = vec![Tag::parse(["h", channel.as_str()]).unwrap()];
    all_tags.extend(
        tags.iter()
            .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
    );
    let event = EventBuilder::new(Kind::Custom(9), "via the relay")
        .tags(all_tags)
        .sign_with_keys(&state.relay_keypair)
        .expect("sign relay message");
    state
        .db
        .insert_event(
            buzz_db::Scope::Channel(tenant.community(), channel_id),
            &event,
        )
        .await
        .expect("store relay-signed message");
    event
}

/// A reaction is indexed under its target's effective author, so the author
/// reads it by `#p` and the reactor does not, with or without a `p` tag, and
/// COUNT agrees with REQ, for one `#p` value or several. Mutation: drop the
/// derived mention insert, the `#p` match on `derived_recipients`, or the
/// multi-value `#p` recipient load → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_reaction_is_indexed_under_its_targets_effective_author() {
    let recorder = DebuggingRecorder::new();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let state = state().await;
    let tenant = community(&state, "reaction-recipients").await;
    let author = Keys::generate();
    let reactor = Keys::generate();
    let author_hex = author.public_key().to_hex();
    let reactor_hex = reactor.public_key().to_hex();
    let channel_id = create_channel(&state, &tenant, &author, &[]).await;
    let channel = channel_id.to_string();
    publish(
        &state,
        &tenant,
        &author,
        9000,
        "",
        &[&["h", &channel], &["p", &reactor_hex]],
    )
    .await;
    let message = publish(&state, &tenant, &author, 9, "hello", &[&["h", &channel]]).await;
    let message_id = message.id.to_hex();

    let untagged = publish(&state, &tenant, &reactor, 7, "+", &[&["e", &message_id]]).await;
    let by_author = json!({"kinds": [7], "#p": [author_hex]});
    assert_eq!(
        req_event_ids(&state, &tenant, &author, by_author.clone()).await,
        vec![untagged.id.to_hex()],
        "the author reads an untagged reaction to their message"
    );
    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &reactor,
            json!({"kinds": [7], "#p": [reactor_hex]})
        )
        .await,
        Vec::<String>::new(),
        "the reactor is not a recipient of their own reaction"
    );
    assert_eq!(
        mention_pubkeys(&state, &tenant, &untagged).await,
        vec![author_hex.clone()]
    );

    // A reaction that also tags the author yields one mention row, not two.
    let tagged = publish(
        &state,
        &tenant,
        &reactor,
        7,
        "🎉",
        &[&["e", &message_id], &["p", &author_hex]],
    )
    .await;
    assert_eq!(
        mention_pubkeys(&state, &tenant, &tagged).await,
        vec![author_hex.clone()]
    );

    // A relay-signed message names its author in `actor`; the reaction goes
    // to that author, not to the relay key.
    let relay_signed =
        store_relay_signed(&state, &tenant, channel_id, &[&["actor", &author_hex]]).await;
    let to_relay_signed = publish(
        &state,
        &tenant,
        &reactor,
        7,
        "+",
        &[&["e", &relay_signed.id.to_hex()]],
    )
    .await;
    assert_eq!(
        mention_pubkeys(&state, &tenant, &to_relay_signed).await,
        vec![author_hex.clone()]
    );

    let expected = sorted(vec![
        untagged.id.to_hex(),
        tagged.id.to_hex(),
        to_relay_signed.id.to_hex(),
    ]);
    assert_eq!(
        sorted(req_event_ids(&state, &tenant, &author, by_author.clone()).await),
        expected
    );
    assert_eq!(
        count(&state, &tenant, &author, by_author).await,
        expected.len() as u64,
        "COUNT agrees with REQ"
    );
    // A multi-value `#p` is not pushed into SQL; the post-filter still
    // matches the reactions indexed under the author.
    let by_either = json!({"kinds": [7], "#p": [author_hex, reactor_hex]});
    assert_eq!(
        sorted(req_event_ids(&state, &tenant, &author, by_either.clone()).await),
        expected
    );
    assert_eq!(
        count(&state, &tenant, &author, by_either).await,
        expected.len() as u64,
        "multi-value #p COUNT agrees with REQ"
    );

    // A relay-signed message that names no author falls back to the relay key.
    let anonymous = store_relay_signed(&state, &tenant, channel_id, &[]).await;
    let to_anonymous = publish(
        &state,
        &tenant,
        &reactor,
        7,
        "+",
        &[&["e", &anonymous.id.to_hex()]],
    )
    .await;
    assert_eq!(
        mention_pubkeys(&state, &tenant, &to_anonymous).await,
        vec![state.relay_keypair.public_key().to_hex()]
    );

    assert_eq!(
        derived_outcomes(&recorder),
        ["duplicate", "fallback_pubkey", "inserted", "inserted"]
    );
}

/// Only reactions take a recipient from the mention index. For other kinds a
/// mention row that no literal `p` tag matches, such as a workflow owner's
/// attribution, still fails the `#p` re-check. Mutation: derive recipients
/// for every kind → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_mention_row_without_a_p_tag_matches_only_for_reactions() {
    let state = state().await;
    let tenant = community(&state, "reaction-recipients-other-kinds").await;
    let owner = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let workflow_message = store_relay_signed(
        &state,
        &tenant,
        channel_id,
        &[&["p", &owner_hex, "", "owner"], &["buzz:workflow", "true"]],
    )
    .await;
    sqlx::query(
        "INSERT INTO event_mentions \
         (community_id, pubkey_hex, event_id, event_created_at, channel_id, event_kind) \
         VALUES ($1, $2, $3, to_timestamp($4), $5, 9)",
    )
    .bind(tenant.community().as_uuid())
    .bind(&owner_hex)
    .bind(workflow_message.id.as_bytes().as_slice())
    .bind(workflow_message.created_at.as_secs() as f64)
    .bind(channel_id)
    .execute(state.db.pool())
    .await
    .expect("index the attribution as a mention");

    let other_hex = Keys::generate().public_key().to_hex();
    for p_values in [vec![owner_hex.clone()], vec![owner_hex.clone(), other_hex]] {
        assert_eq!(
            req_event_ids(
                &state,
                &tenant,
                &owner,
                json!({"kinds": [9], "#p": p_values})
            )
            .await,
            Vec::<String>::new(),
            "#p {p_values:?}"
        );
    }
}

/// A derived recipient reads a reaction only while it can read the reaction's
/// channel: once the target's author leaves a private channel, `#p` REQ and
/// COUNT return none of its reactions to them.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_derived_recipient_outside_the_channel_reads_nothing() {
    let state = state().await;
    let tenant = community(&state, "reaction-recipient-access").await;
    let owner = Keys::generate();
    let author = Keys::generate();
    let reactor = Keys::generate();
    let author_hex = author.public_key().to_hex();
    let reactor_hex = reactor.public_key().to_hex();
    let channel_id = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
    let channel = channel_id.to_string();
    for member in [&author_hex, &reactor_hex] {
        publish(
            &state,
            &tenant,
            &owner,
            9000,
            "",
            &[&["h", &channel], &["p", member]],
        )
        .await;
    }
    let message = publish(&state, &tenant, &author, 9, "hello", &[&["h", &channel]]).await;
    let reaction = publish(
        &state,
        &tenant,
        &reactor,
        7,
        "+",
        &[&["e", &message.id.to_hex()]],
    )
    .await;
    let by_author = json!({"kinds": [7], "#p": [author_hex]});
    assert_eq!(
        req_event_ids(&state, &tenant, &author, by_author.clone()).await,
        vec![reaction.id.to_hex()],
        "a member reads the untagged reaction to their message"
    );
    assert_eq!(count(&state, &tenant, &author, by_author.clone()).await, 1);

    publish(
        &state,
        &tenant,
        &owner,
        9001,
        "",
        &[&["h", &channel], &["p", &author_hex]],
    )
    .await;
    assert_eq!(
        req_event_ids(&state, &tenant, &author, by_author.clone()).await,
        Vec::<String>::new(),
        "a removed author reads no reaction from the channel"
    );
    assert_eq!(count(&state, &tenant, &author, by_author).await, 0);
}

/// Register `reader` on `state` as a connected client holding one live
/// subscription to `filter` in `channel_id`, and return its outbound frames.
fn subscribe(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    channel_id: uuid::Uuid,
    filter: Value,
) -> tokio::sync::mpsc::Receiver<axum::extract::ws::Message> {
    let conn_id = uuid::Uuid::new_v4();
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    state.conn_manager.register(
        conn_id,
        tx,
        tokio::sync::mpsc::channel(4).0,
        tokio::sync::mpsc::channel(1).0,
        None,
        tokio_util::sync::CancellationToken::new(),
        tenant.community(),
        Arc::new(std::sync::atomic::AtomicU8::new(0)),
        Arc::new(tokio::sync::Mutex::new(Default::default())),
        3,
        crate::state::CommunityConnectionControl::new(tokio_util::sync::CancellationToken::new()),
    );
    state
        .conn_manager
        .set_authenticated_pubkey(conn_id, reader.public_key().to_bytes().to_vec());
    state.sub_registry.register_scoped(
        tenant.community(),
        conn_id,
        "live".into(),
        vec![serde_json::from_value(filter).expect("filter")],
        Some(channel_id),
    );
    rx
}

/// The ids of every EVENT frame delivered so far.
fn delivered_ids(rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>) -> Vec<String> {
    let mut ids = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: Value = serde_json::from_str(&text).expect("relay frame");
        if message[0] == "EVENT" {
            ids.push(message[2]["id"].as_str().expect("event id").to_owned());
        }
    }
    ids
}

/// An untagged reaction reaches its target's author live on another relay
/// node. Redis carries only the event, so the receiving node reads the
/// reaction's derived recipient from `event_mentions` before matching `#p`
/// subscriptions. Mutation: skip that read → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_untagged_reaction_reaches_its_author_live_on_another_node() {
    let accepting = state().await;
    let receiving = state().await;
    let tenant = community(&accepting, "reaction-recipient-cross-node").await;
    let owner = Keys::generate();
    let author = Keys::generate();
    let reactor = Keys::generate();
    let author_hex = author.public_key().to_hex();
    let channel_id =
        create_channel(&accepting, &tenant, &owner, &[&["visibility", "private"]]).await;
    let channel = channel_id.to_string();
    for member in [&author_hex, &reactor.public_key().to_hex()] {
        publish(
            &accepting,
            &tenant,
            &owner,
            9000,
            "",
            &[&["h", &channel], &["p", member]],
        )
        .await;
    }
    let message = publish(
        &accepting,
        &tenant,
        &author,
        9,
        "hello",
        &[&["h", &channel]],
    )
    .await;
    let mut frames = subscribe(
        &receiving,
        &tenant,
        &author,
        channel_id,
        json!({"kinds": [7], "#h": [channel], "#p": [author_hex]}),
    );
    let reaction = publish(
        &accepting,
        &tenant,
        &reactor,
        7,
        "+",
        &[&["h", &channel], &["e", &message.id.to_hex()]],
    )
    .await;

    crate::handlers::event::fan_out_pubsub_event(
        &receiving,
        buzz_pubsub::ChannelEvent {
            community_id: tenant.community(),
            topic: buzz_pubsub::EventTopic::Channel(channel_id),
            channel_id: Some(channel_id),
            event: reaction.clone(),
        },
    )
    .await;

    assert_eq!(delivered_ids(&mut frames), vec![reaction.id.to_hex()]);
}

/// When the receiving node cannot read derived recipients from Postgres, an
/// untagged reaction misses the target author's live `#p` subscription and
/// reports `RecipientsUnread`, while a historical `#p` REQ against a healthy
/// database still recovers the reaction.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_recipient_read_misses_live_delivery_and_recovers_on_history_req() {
    let accepting = state().await;
    let receiving = state().await;
    let tenant = community(&accepting, "reaction-recipient-cross-node-recovery").await;
    let owner = Keys::generate();
    let author = Keys::generate();
    let reactor = Keys::generate();
    let author_hex = author.public_key().to_hex();
    let channel_id =
        create_channel(&accepting, &tenant, &owner, &[&["visibility", "private"]]).await;
    let channel = channel_id.to_string();
    for member in [&author_hex, &reactor.public_key().to_hex()] {
        publish(
            &accepting,
            &tenant,
            &owner,
            9000,
            "",
            &[&["h", &channel], &["p", member]],
        )
        .await;
    }
    let message = publish(
        &accepting,
        &tenant,
        &author,
        9,
        "hello",
        &[&["h", &channel]],
    )
    .await;
    let filter = json!({"kinds": [7], "#h": [channel], "#p": [author_hex]});
    let mut frames = subscribe(&receiving, &tenant, &author, channel_id, filter.clone());
    let reaction = publish(
        &accepting,
        &tenant,
        &reactor,
        7,
        "+",
        &[&["h", &channel], &["e", &message.id.to_hex()]],
    )
    .await;

    receiving.db.pool().close().await;
    let delivery = crate::handlers::event::fan_out_pubsub_event(
        &receiving,
        buzz_pubsub::ChannelEvent {
            community_id: tenant.community(),
            topic: buzz_pubsub::EventTopic::Channel(channel_id),
            channel_id: Some(channel_id),
            event: reaction.clone(),
        },
    )
    .await;

    assert_eq!(
        delivery,
        crate::handlers::event::PubsubDelivery::RecipientsUnread
    );
    assert!(delivered_ids(&mut frames).is_empty());
    assert_eq!(
        req_event_ids(&accepting, &tenant, &author, filter).await,
        vec![reaction.id.to_hex()]
    );
}
