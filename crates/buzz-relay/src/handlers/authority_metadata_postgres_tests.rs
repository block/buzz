//! Postgres-backed tests for who reads a private authority channel's
//! kind:39000 beyond its members (NIP-MA): its authority, always, and its
//! creator until the authority's first list. Neither is a member. Every read
//! path is covered: REQ, COUNT, `/query`, `/count` and live delivery.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::Keys;
use uuid::Uuid;

use super::group_state_postgres_tests::{community, create_channel, req_event_ids, state};
use super::membership_authority_postgres_tests::with_flag;
use crate::state::AppState;

/// A private channel naming a fresh authority, created by a fresh creator.
pub(super) struct Sealed {
    pub(super) channel: Uuid,
    pub(super) creator: Keys,
    pub(super) authority: Keys,
}

pub(super) async fn sealed(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    visibility: &str,
) -> Sealed {
    let (creator, authority) = (Keys::generate(), Keys::generate());
    let channel = create_channel(
        state,
        tenant,
        &creator,
        &[
            &["visibility", visibility],
            &["membership_authority", &authority.public_key().to_hex()],
        ],
    )
    .await;
    Sealed {
        channel,
        creator,
        authority,
    }
}

/// One WebSocket COUNT as `reader`: what the relay counts for `filter`.
pub(super) async fn count(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
) -> u64 {
    count_scoped(state, tenant, reader, filter, None).await
}

/// [`count`] for a token limited to `channels`, when given.
pub(super) async fn count_scoped(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
    channels: Option<Vec<Uuid>>,
) -> u64 {
    let (conn, mut frames) =
        super::group_state_postgres_tests::test_conn_scoped(tenant, reader, 256, channels);
    let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
    crate::handlers::count::handle_count("c".into(), vec![filter], conn, state.clone()).await;
    while let Ok(frame) = frames.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("relay frame");
        match message[0].as_str() {
            Some("COUNT") => return message[2]["count"].as_u64().expect("count"),
            other => panic!("unexpected frame {other:?}: {text}"),
        }
    }
    panic!("no COUNT reply");
}

/// `POST /query` and `POST /count` as `reader`: the ids of the rows the filter
/// returns and the number it counts, both through the production handlers.
pub(super) async fn http_read(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
) -> (Vec<String>, u64) {
    let filters = serde_json::json!([filter]);
    let rows =
        crate::api::bridge::query_member_events_as(state, tenant, reader.public_key(), &filters)
            .await
            .expect("query");
    let mut ids: Vec<String> = rows
        .iter()
        .map(|row| row["id"].as_str().expect("id").to_string())
        .collect();
    ids.sort();
    let counted =
        crate::api::bridge::count_member_events_as(state, tenant, reader.public_key(), &filters)
            .await
            .expect("count");
    (ids, counted)
}

/// A connected `reader` holding one live REQ for `filter`, as the relay
/// registers it: its frames after the history's EOSE are what live delivery
/// sends.
pub(super) async fn live_reader(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
) -> tokio::sync::mpsc::Receiver<axum::extract::ws::Message> {
    live_reader_scoped(state, tenant, reader, filter, None).await
}

/// [`live_reader`] for a token limited to `channels`, when given.
pub(super) async fn live_reader_scoped(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
    channels: Option<Vec<Uuid>>,
) -> tokio::sync::mpsc::Receiver<axum::extract::ws::Message> {
    // Whatever the test did before has finished sending its events: a
    // subscriber registered while a fan-out is still running can be sent the
    // event it was about to be sent as history too.
    super::event::test_dispatch::settled().await;
    let (conn, mut frames) =
        super::group_state_postgres_tests::test_conn_scoped(tenant, reader, 256, channels);
    state.conn_manager.register(
        conn.conn_id,
        conn.send_tx.clone(),
        conn.ctrl_tx.clone(),
        tokio::sync::mpsc::channel(1).0,
        None,
        conn.cancel.clone(),
        conn.tenant.community(),
        Arc::clone(&conn.backpressure_count),
        Arc::clone(&conn.subscriptions),
        3,
        crate::state::CommunityConnectionControl::new(conn.cancel.clone()),
    );
    state
        .conn_manager
        .set_authenticated_pubkey(conn.conn_id, reader.public_key().to_bytes().to_vec());
    let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
    crate::handlers::req::handle_req("live".into(), vec![filter], vec![None], conn, state.clone())
        .await;
    // Drain the history: everything up to and including EOSE, or the relay's
    // refusal of the REQ (a token's scope may not allow what it names).
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), frames.recv())
            .await
            .expect("history in time")
            .expect("open connection");
        if let axum::extract::ws::Message::Text(text) = frame {
            if text.contains("\"EOSE\"") || text.contains("\"CLOSED\"") {
                return frames;
            }
        }
    }
}

/// The ids of the EVENT frames a live connection was sent since the last read.
pub(super) async fn live_events(
    frames: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) -> Vec<String> {
    // Every fan-out the test caused has run to its end: a frame it sent is in
    // the queue, and a delivery that did not happen will not happen later.
    super::event::test_dispatch::settled().await;
    let mut seen = Vec::new();
    while let Ok(frame) = frames.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("relay frame");
        if message[0] == "EVENT" {
            seen.push(message[2]["id"].as_str().unwrap_or_default().to_owned());
        }
    }
    seen
}

/// The channel's kind:39000 id, as the database holds it.
pub(super) async fn metadata_id(state: &AppState, tenant: &TenantContext, channel: Uuid) -> String {
    super::group_state_postgres_tests::metadata_event_id(state, tenant, channel).await
}

/// In a private authority channel its authority and its creator, who are not
/// members, read the channel's kind:39000 over REQ, COUNT, `/query` and
/// `/count`; an outsider reads nothing. They read that kind only: not the
/// channel's kind:39001, and not another authority channel's kind:39000.
/// Mutation: drop `grant_group_metadata` in the REQ path, the COUNT path or
/// the bridge → the matching path goes RED; drop the bridge's
/// `group_metadata_admitted` pass-through → `/query` goes RED; admit every
/// kind in the `push_channel_scope` arm → the 39001 row goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_authority_and_the_creator_read_the_metadata_of_a_private_authority_channel() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-metadata-read").await;
    let sealed = sealed(&state, &tenant, "private").await;
    let other = self::sealed(&state, &tenant, "private").await;
    let outsider = Keys::generate();
    let channel = sealed.channel.to_string();
    let metadata = metadata_id(&state, &tenant, sealed.channel).await;
    let other_metadata = metadata_id(&state, &tenant, other.channel).await;

    let by_d = serde_json::json!({"kinds": [39000], "#d": [channel]});
    let both_kinds = serde_json::json!({"kinds": [39000, 39001], "#d": [channel]});
    let two_channels =
        serde_json::json!({"kinds": [39000], "#d": [channel, other.channel.to_string()]});
    for (who, name, reads) in [
        (&sealed.authority, "the authority", true),
        (&sealed.creator, "the creator", true),
        (&outsider, "an outsider", false),
        (&other.authority, "another channel's authority", false),
    ] {
        let expected = if reads {
            vec![metadata.clone()]
        } else {
            vec![]
        };
        assert_eq!(
            req_event_ids(&state, &tenant, who, by_d.clone()).await,
            expected,
            "REQ: {name}"
        );
        assert_eq!(
            count(&state, &tenant, who, by_d.clone()).await,
            expected.len() as u64,
            "COUNT: {name}"
        );
        assert_eq!(
            http_read(&state, &tenant, who, by_d.clone()).await,
            (expected.clone(), expected.len() as u64),
            "/query and /count: {name}"
        );
        // Only the kind:39000 is granted, though the filter asks for more.
        assert_eq!(
            req_event_ids(&state, &tenant, who, both_kinds.clone()).await,
            expected,
            "REQ, two kinds: {name}"
        );
        assert_eq!(
            http_read(&state, &tenant, who, both_kinds.clone()).await,
            (expected.clone(), expected.len() as u64),
            "/query and /count, two kinds: {name}"
        );
    }
    // Naming two channels, each reader gets only its own.
    for (who, expected) in [
        (&sealed.authority, vec![metadata.clone()]),
        (&other.authority, vec![other_metadata.clone()]),
        (&sealed.creator, vec![metadata.clone()]),
    ] {
        let mut got = req_event_ids(&state, &tenant, who, two_channels.clone()).await;
        got.sort();
        assert_eq!(got, expected);
    }
}

/// `#h` values that normalize to one channel (the same UUID in two spellings, or
/// a channel and a malformed value) are one requested channel in a filter the
/// query builder sees as several values. The reader of a channel's metadata
/// only, who has a second private channel it must not read, counts and reads
/// that one channel's kind:39000 and nothing of the other, over WS COUNT, REQ,
/// `/query` and `/count`. (COUNT took its single-channel shortcut from the
/// normalized set while the query it built had no channel, and counted every
/// channel's kind:39000.)
/// Mutation: take COUNT's `ch_id` from the normalized set again
/// (`(requested_channels.len() == 1).then_some(authorized_requested[0])`) → the
/// WS COUNT rows count the other channel too (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn h_values_that_normalize_to_one_channel_keep_the_count_in_that_channel() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-metadata-normalized-h").await;
    let sealed = sealed(&state, &tenant, "private").await;
    let other = self::sealed(&state, &tenant, "private").await;
    let meta = metadata_id(&state, &tenant, sealed.channel).await;
    let other_meta = metadata_id(&state, &tenant, other.channel).await;
    assert_ne!(meta, other_meta);
    let lower = sealed.channel.to_string();
    let upper = lower.to_uppercase();
    let filters = [
        serde_json::json!({"kinds": [39000], "#h": [lower]}),
        serde_json::json!({"kinds": [39000], "#h": [lower, upper]}),
        serde_json::json!({"kinds": [39000], "#h": [lower, "not-a-channel"]}),
        serde_json::json!({"kinds": [39000, 9], "#h": [lower, upper]}),
    ];
    for filter in &filters {
        assert_eq!(
            count(&state, &tenant, &sealed.authority, filter.clone()).await,
            1,
            "WS COUNT {filter}"
        );
        assert_eq!(
            req_event_ids(&state, &tenant, &sealed.authority, filter.clone()).await,
            vec![meta.clone()],
            "REQ {filter}"
        );
        assert_eq!(
            http_read(&state, &tenant, &sealed.authority, filter.clone()).await,
            (vec![meta.clone()], 1),
            "/query and /count {filter}"
        );
    }
}

/// The metadata-only grants come with the reader's member channels, in the
/// one read and the one cache entry, and are dropped when a grant changes: a
/// reader's later metadata reads cost a cache lookup (a community with no
/// authority channel pays one cached empty answer), and a write that changes a
/// grant drops the entry. A read that follows an unannounced change in the
/// database is served from the entry (the stale answer is what proves it is
/// cached), and one that follows the drop sees the change; a read that names
/// the channel asks the database and sees it at once. The grants are in none of
/// the reader's channel sets.
/// Mutation: read the member channels from the database on every call
/// instead of the cache → the second read follows the change (RED); drop the
/// invalidation from `invalidate_metadata_grants` → the read after the drop
/// is stale (RED); drop the entry drop from channel creation → the key's
/// earlier empty entry hides its new channel (RED); put the grants in
/// `implicit` → the reader's channel set holds a channel it is no member of
/// (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_metadata_grants_are_cached_and_dropped_when_a_grant_changes() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-metadata-cache").await;
    let authority = Keys::generate();
    let creator = Keys::generate();
    let community_id = tenant.community();
    let key = authority.public_key().to_bytes();
    // Before any channel names it, the authority's grants are empty, and cached.
    assert!(state
        .get_channel_access_cached(community_id, &key)
        .await
        .expect("access")
        .metadata_grants()
        .is_empty());
    // Creating a channel that names it drops that entry: the grant is seen at once.
    let channel = create_channel(
        &state,
        &tenant,
        &creator,
        &[
            &["visibility", "private"],
            &["membership_authority", &authority.public_key().to_hex()],
        ],
    )
    .await;
    let metadata = metadata_id(&state, &tenant, channel).await;
    let by_d = serde_json::json!({"kinds": [39000], "#d": [channel.to_string()]});
    assert_eq!(
        req_event_ids(&state, &tenant, &authority, by_d.clone()).await,
        vec![metadata.clone()]
    );
    let access = state
        .get_channel_access_cached(community_id, &key)
        .await
        .expect("access");
    assert_eq!(access.metadata_grants(), [channel]);
    assert!(
        !access.implicit.contains(&channel),
        "a metadata grant is no membership and joins no channel set"
    );
    // The database changes behind the cache: the entry still serves a list read
    // (which names nothing the lookup could be asked about), while a read that
    // names the channel asks the database and sees the change at once.
    let list = serde_json::json!({"kinds": [39000]});
    assert_eq!(
        req_event_ids(&state, &tenant, &authority, list.clone()).await,
        vec![metadata.clone()]
    );
    sqlx::query(
        "UPDATE channels SET membership_authority = NULL WHERE community_id = $1 AND id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel)
    .execute(state.db.pool())
    .await
    .expect("change the grant");
    assert_eq!(
        req_event_ids(&state, &tenant, &authority, list.clone()).await,
        vec![metadata],
        "a cached grant is served to a list read until it is dropped"
    );
    assert!(
        req_event_ids(&state, &tenant, &authority, by_d)
            .await
            .is_empty(),
        "a read that names the channel does not take the cached grant"
    );
    // The drop makes the change visible to the list read too.
    state.invalidate_metadata_grants(&tenant, channel, &key);
    assert!(
        req_event_ids(&state, &tenant, &authority, list)
            .await
            .is_empty(),
        "the dropped grant is read again"
    );
}

/// A reader's cached member channels, which carry its metadata grants, can
/// predate a channel created on another pod. A read that names the channel
/// asks the database in its named lookup, so a plain `#d` read, and a live
/// `#d` subscription whose scope is fixed at registration, find it without a
/// reconnect; a strong read refreshes the cached half, so even a read that
/// names nothing sees it. A read that is neither keeps what the cache says
/// until the entry is dropped or ages out.
/// Mutation: take the named lookup's grants out of `NamedGrants::metadata_with`
/// → the named read and the live subscription miss it (RED); drop the strong
/// read's refresh of a kind:39000 list in `strong_read_needs_member_refresh`
/// → the strong list misses it (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_created_behind_a_cached_miss_is_found_by_a_named_or_strong_read() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-metadata-miss").await;
    let (creator, authority) = (Keys::generate(), Keys::generate());
    let community_id = tenant.community();
    let key = authority.public_key().to_bytes().to_vec();
    // The authority's entry is cached with no grant.
    state
        .get_channel_access_cached(community_id, &key)
        .await
        .expect("warm the entry");
    let channel = create_channel(
        &state,
        &tenant,
        &creator,
        &[
            &["visibility", "private"],
            &["membership_authority", &authority.public_key().to_hex()],
        ],
    )
    .await;
    let metadata = metadata_id(&state, &tenant, channel).await;
    // This pod heard of the creation and dropped the entry. Put the old one
    // back, as it stays on a pod that never hears of it.
    let stale = || state.seed_member_channels((community_id, key.clone()), Default::default());
    let by_d = serde_json::json!({"kinds": [39000], "#d": [channel.to_string()]});
    let list = serde_json::json!({"kinds": [39000]});
    let strong = serde_json::json!({"kinds": [39000], "consistency": "strong"});

    // A read that names nothing keeps what the cache says.
    stale();
    assert!(
        !http_read(&state, &tenant, &authority, list.clone())
            .await
            .0
            .contains(&metadata),
        "a list read is served from the cached miss"
    );
    // A read that names it confirms the miss: REQ, COUNT, `/query`, `/count`.
    stale();
    assert_eq!(
        req_event_ids(&state, &tenant, &authority, by_d.clone()).await,
        vec![metadata.clone()],
        "REQ"
    );
    assert_eq!(count(&state, &tenant, &authority, by_d.clone()).await, 1);
    assert_eq!(
        http_read(&state, &tenant, &authority, by_d.clone()).await,
        (vec![metadata.clone()], 1),
        "/query and /count"
    );
    // A live subscription's scope is fixed at registration, from the
    // confirmed grant: the re-signed event reaches it.
    stale();
    let mut live = live_reader(&state, &tenant, &authority, by_d.clone()).await;
    super::side_effects::emit_group_discovery_events(&tenant, &state, channel)
        .await
        .expect("re-sign the discovery events");
    let fresh = metadata_id(&state, &tenant, channel).await;
    assert_eq!(live_events(&mut live).await, vec![fresh.clone()]);
    // A strong read of a list refreshes the cached half and finds it.
    stale();
    assert!(
        http_read(&state, &tenant, &authority, strong)
            .await
            .0
            .contains(&fresh),
        "a strong list read sees the channel"
    );
}

/// The grant is for a private channel that names an authority: an ordinary
/// private channel is still unread by a stranger, and an open authority
/// channel's metadata is still public. (The database tests pin the grant's
/// own scope, `only_a_private_authority_channel_grants_its_metadata`.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_ordinary_or_open_channel_grants_nothing_new() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-metadata-scope").await;
    let creator = Keys::generate();
    let ordinary = create_channel(&state, &tenant, &creator, &[&["visibility", "private"]]).await;
    let stranger = Keys::generate();
    let by_d = |channel: Uuid| serde_json::json!({"kinds": [39000], "#d": [channel.to_string()]});
    // The creator of an ordinary private channel is its owner and reads it.
    assert_eq!(
        req_event_ids(&state, &tenant, &creator, by_d(ordinary))
            .await
            .len(),
        1
    );
    assert!(req_event_ids(&state, &tenant, &stranger, by_d(ordinary))
        .await
        .is_empty());

    let open = sealed(&state, &tenant, "open").await;
    for who in [&stranger, &open.creator, &open.authority] {
        assert_eq!(
            req_event_ids(&state, &tenant, who, by_d(open.channel))
                .await
                .len(),
            1,
            "an open channel's metadata is public"
        );
    }
}

/// Live delivery follows the read rule: when the relay re-signs the channel's
/// kind:39000, its authority and its creator, who hold a subscription on it,
/// are sent the new event; an outsider's subscription is not. The creation's
/// fan-out is settled before they subscribe, so the one event each is sent is
/// the re-signed one.
/// Mutation: drop the kind:39000 arm of the fan-out gate
/// (`group_metadata_readers` in `check_channel_fanout_access`) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_resigned_metadata_event_reaches_the_authority_and_the_creator_live() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-metadata-live").await;
    let sealed = sealed(&state, &tenant, "private").await;
    // The creation's own fan-out runs in a task of its own. Let it finish
    // before the subscribers register: a slow one would deliver the original
    // kind:39000 to them as well, and the test would read it as the re-signed
    // event's.
    super::event::test_dispatch::settled().await;
    let outsider = Keys::generate();
    let filter = serde_json::json!({"kinds": [39000], "#d": [sealed.channel.to_string()]});

    let mut authority = live_reader(&state, &tenant, &sealed.authority, filter.clone()).await;
    let mut creator = live_reader(&state, &tenant, &sealed.creator, filter.clone()).await;
    let mut stranger = live_reader(&state, &tenant, &outsider, filter).await;

    super::side_effects::emit_group_discovery_events(&tenant, &state, sealed.channel)
        .await
        .expect("re-sign the discovery events");
    let fresh = metadata_id(&state, &tenant, sealed.channel).await;

    assert_eq!(live_events(&mut authority).await, vec![fresh.clone()]);
    assert_eq!(live_events(&mut creator).await, vec![fresh]);
    assert!(live_events(&mut stranger).await.is_empty());
}

/// One historical REQ as `reader` with a token limited to `channels`: the ids
/// it is served before EOSE.
pub(super) async fn req_ids_scoped(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
    channels: Vec<Uuid>,
) -> Vec<String> {
    req_ids_with(state, tenant, reader, filter, Some(channels)).await
}

/// One historical REQ as `reader`: the ids it is served before EOSE, or none
/// when the relay closes it (a refused REQ serves nothing).
pub(super) async fn req_ids(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
) -> Vec<String> {
    req_ids_with(state, tenant, reader, filter, None).await
}

async fn req_ids_with(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
    channels: Option<Vec<Uuid>>,
) -> Vec<String> {
    let (conn, mut frames) =
        super::group_state_postgres_tests::test_conn_scoped(tenant, reader, 256, channels);
    let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
    crate::handlers::req::handle_req("s".into(), vec![filter], vec![None], conn, state.clone())
        .await;
    let mut ids = Vec::new();
    while let Ok(frame) = frames.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("relay frame");
        match message[0].as_str() {
            Some("EVENT") => ids.push(message[2]["id"].as_str().expect("id").to_owned()),
            Some("EOSE") | Some("CLOSED") => break,
            other => panic!("unexpected frame {other:?}: {text}"),
        }
    }
    ids.sort();
    ids
}

/// A token limited to channel X is no wider than X for the readers of an
/// authority channel's metadata: a key that is the authority of X and of Y, and
/// the creator of both, reads Y's kind:39000 with an unscoped token but not
/// with one limited to X, over REQ, COUNT and live delivery, and still reads
/// X's. (The grant is an extra on top of channel access, so it must not widen
/// the token.)
/// Mutation: drop the `within_token_scope` narrowing of the grant in the REQ
/// handler, the COUNT handler → the matching path goes RED (live routing
/// follows the REQ's set).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_scoped_token_reads_no_other_channels_metadata_by_grant() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-metadata-token").await;
    let (creator, authority) = (Keys::generate(), Keys::generate());
    let mut make = Vec::new();
    for _ in 0..2 {
        make.push(
            create_channel(
                &state,
                &tenant,
                &creator,
                &[
                    &["visibility", "private"],
                    &["membership_authority", &authority.public_key().to_hex()],
                ],
            )
            .await,
        );
    }
    let (x, y) = (make[0], make[1]);
    let both = serde_json::json!({"kinds": [39000], "#d": [x.to_string(), y.to_string()]});
    let only_y = serde_json::json!({"kinds": [39000], "#d": [y.to_string()]});
    for who in [&authority, &creator] {
        // (The live half below re-signs Y's metadata, so read the ids afresh.)
        let (x_meta, y_meta) = (
            metadata_id(&state, &tenant, x).await,
            metadata_id(&state, &tenant, y).await,
        );
        // Unscoped, it reads both.
        let mut all = vec![x_meta.clone(), y_meta.clone()];
        all.sort();
        let mut got = req_event_ids(&state, &tenant, who, both.clone()).await;
        got.sort();
        assert_eq!(got, all, "unscoped REQ");
        // Limited to X, it reads X and not Y.
        assert_eq!(
            req_ids_scoped(&state, &tenant, who, both.clone(), vec![x]).await,
            vec![x_meta.clone()],
            "scoped REQ"
        );
        assert!(
            req_ids_scoped(&state, &tenant, who, only_y.clone(), vec![x])
                .await
                .is_empty()
        );
        assert_eq!(
            count_scoped(&state, &tenant, who, both.clone(), Some(vec![x])).await,
            1,
            "scoped COUNT"
        );
        assert_eq!(
            count_scoped(&state, &tenant, who, only_y.clone(), Some(vec![x])).await,
            0
        );
        assert_eq!(count(&state, &tenant, who, both.clone()).await, 2);

        // Live: re-signing Y's metadata reaches the scoped subscriber not at all.
        let mut live =
            live_reader_scoped(&state, &tenant, who, only_y.clone(), Some(vec![x])).await;
        super::side_effects::emit_group_discovery_events(&tenant, &state, y)
            .await
            .expect("re-sign");
        assert!(live_events(&mut live).await.is_empty(), "scoped live");
    }
}

/// An explicit `#h` read of a private authority channel's kind:39000 is
/// honored for its nonmember authority and for its creator until the first
/// list, over REQ, WS COUNT and HTTP `/query` and `/count`, and a filter that
/// asks for more kinds gets that kind only. Everyone else, and the creator once
/// the authority has signed a list, reads nothing.
/// Mutation: drop `metadata_read_channels` from the REQ authorization, the
/// COUNT arm, or either bridge arm → the matching path goes RED; drop the
/// channel-id clearing in `grant_group_metadata` → the REQ and COUNT rows go
/// RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_explicit_h_read_of_a_private_authority_channels_metadata_is_honored() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-metadata-h").await;
    let sealed = sealed(&state, &tenant, "private").await;
    let outsider = Keys::generate();
    let channel = sealed.channel.to_string();
    let meta = metadata_id(&state, &tenant, sealed.channel).await;
    let by_h = serde_json::json!({"kinds": [39000], "#h": [channel]});
    let mixed = serde_json::json!({"kinds": [39000, 39001, 9], "#h": [channel]});

    let reads = |who: Keys, filter: serde_json::Value| {
        let (state, tenant) = (state.clone(), tenant.clone());
        async move {
            (
                req_ids(&state, &tenant, &who, filter.clone()).await,
                count(&state, &tenant, &who, filter.clone()).await,
                http_read(&state, &tenant, &who, filter).await,
            )
        }
    };
    for (who, name) in [
        (&sealed.authority, "the authority"),
        (&sealed.creator, "the creator"),
    ] {
        for filter in [&by_h, &mixed] {
            let (req, counted, (query, bridge_count)) = reads(who.clone(), filter.clone()).await;
            assert_eq!(req, vec![meta.clone()], "{name}: REQ {filter}");
            assert_eq!(counted, 1, "{name}: COUNT {filter}");
            assert_eq!(query, vec![meta.clone()], "{name}: /query {filter}");
            assert_eq!(bridge_count, 1, "{name}: /count {filter}");
        }
    }
    let (req, counted, (query, bridge_count)) = reads(outsider.clone(), by_h.clone()).await;
    assert!(req.is_empty() && counted == 0 && query.is_empty() && bridge_count == 0);

    // The first list ends the creator's read (the authority's list, as the
    // relay will store it).
    super::membership_authority_postgres_tests::plant_authority_list(
        &state,
        &tenant,
        sealed.channel,
        &sealed.authority,
        false,
    )
    .await;
    // Accepting that list drops the creator's cached grant (a later change).
    state.invalidate_metadata_grants(
        &tenant,
        sealed.channel,
        &sealed.creator.public_key().to_bytes(),
    );
    let (req, counted, (query, bridge_count)) = reads(sealed.creator.clone(), by_h.clone()).await;
    assert!(
        req.is_empty() && counted == 0 && query.is_empty() && bridge_count == 0,
        "the creator after the first list"
    );
    let (req, ..) = reads(sealed.authority.clone(), by_h.clone()).await;
    assert_eq!(req.len(), 1, "the authority still reads it");
}

/// The grant joins the query's channel filter before `LIMIT`: a reader who is
/// the authority of a private channel C with the newest metadata, and a member
/// of A, asks for kind:39000 of `#h` A and B with `limit: 1` and gets A's. C's
/// event, which would have taken the one page slot, is not read.
/// Mutation: stop narrowing the grant to the `#h` it was asked for in
/// `grant_group_metadata` → REQ and `/query` return nothing → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_metadata_grant_is_narrowed_to_the_requested_channels_before_the_limit() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-metadata-limit").await;
    let (reader, other) = (Keys::generate(), Keys::generate());
    let a = create_channel(&state, &tenant, &reader, &[&["visibility", "private"]]).await;
    let b = create_channel(&state, &tenant, &other, &[&["visibility", "private"]]).await;
    let c = create_channel(
        &state,
        &tenant,
        &other,
        &[
            &["visibility", "private"],
            &["membership_authority", &reader.public_key().to_hex()],
        ],
    )
    .await;
    // C's metadata is the newest of the three.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    super::side_effects::emit_group_discovery_events(&tenant, &state, c)
        .await
        .expect("re-sign C");
    let a_meta = metadata_id(&state, &tenant, a).await;
    let filter =
        serde_json::json!({"kinds": [39000], "#h": [a.to_string(), b.to_string()], "limit": 1});
    assert_eq!(
        req_ids(&state, &tenant, &reader, filter.clone()).await,
        vec![a_meta.clone()],
        "REQ"
    );
    assert_eq!(
        http_read(&state, &tenant, &reader, filter.clone()).await.0,
        vec![a_meta],
        "/query"
    );
}
