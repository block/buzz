//! Postgres-backed tests for how a channel-scoped token meets the extra reads
//! NIP-MA gives a channel's authority and the keys its list removed.

use nostr::Keys;
use uuid::Uuid;

use super::group_state_postgres_tests::{community, state};
use super::membership_authority_list_postgres_tests::{
    key, list, list_signed, lists_of, naming, now, publish, Sealed,
};
use super::membership_authority_postgres_tests::with_flag;
use super::membership_request_postgres_tests::plant_request;
use super::membership_request_store_postgres_tests::{hex as keyhex, pending, send};

/// A token limited to channel X is no wider than X for the readers of a
/// channel's member list outside the channel: a key that is the authority of
/// X and of Y, or one Y's list removed, reads Y's kind:39002 with an unscoped
/// token but not with one limited to X, over REQ, COUNT and live delivery,
/// and still reads X's.
/// Mutation: drop the `within_token_scope` narrowing of `member_list_channels`
/// in the REQ handler or in the COUNT handler → the matching path goes RED
/// (live routing follows the REQ's set).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_scoped_token_reads_no_other_channels_list_by_grant() {
    use super::authority_metadata_postgres_tests::{
        count_scoped, live_events, live_reader_scoped, req_ids_scoped,
    };
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-token").await;
    let (creator, authority, removed) = (Keys::generate(), Keys::generate(), Keys::generate());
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
        channels.push(Sealed {
            authority: authority.clone(),
            creator: creator.clone(),
            channel,
        });
    }
    let (x, y) = (&channels[0], &channels[1]);
    let (owner, removed_hex) = (key(), removed.public_key().to_hex());
    let t = now();
    for (sealed, at) in [(x, t - 100), (y, t - 100)] {
        publish(
            &state,
            &tenant,
            &authority,
            list(
                &tenant,
                sealed,
                at,
                &[(&owner, "owner"), (&removed_hex, "member")],
            ),
        )
        .await
        .expect("list");
        publish(
            &state,
            &tenant,
            &authority,
            list(&tenant, sealed, at + 10, &[(&owner, "owner")]),
        )
        .await
        .expect("the list removes the member");
    }
    let by_d = |channel: Uuid| serde_json::json!({"kinds": [39002], "#d": [channel.to_string()]});
    let both = serde_json::json!({
        "kinds": [39002],
        "#d": [x.channel.to_string(), y.channel.to_string()]
    });
    for (who, name) in [(&authority, "the authority"), (&removed, "a removed key")] {
        let (x_list, y_list) = (
            lists_of(&state, &tenant, x.channel).await,
            lists_of(&state, &tenant, y.channel).await,
        );
        let (x_id, y_id) = (hex::encode(&x_list[0].1), hex::encode(&y_list[0].1));
        // Unscoped it reads both lists.
        let mut got =
            super::group_state_postgres_tests::req_event_ids(&state, &tenant, who, both.clone())
                .await;
        got.sort();
        let mut all = vec![x_id.clone(), y_id.clone()];
        all.sort();
        assert_eq!(got, all, "{name}: unscoped REQ");
        // Limited to X it reads X's list and not Y's.
        assert_eq!(
            req_ids_scoped(&state, &tenant, who, both.clone(), vec![x.channel]).await,
            vec![x_id.clone()],
            "{name}: scoped REQ"
        );
        assert!(
            req_ids_scoped(&state, &tenant, who, by_d(y.channel), vec![x.channel])
                .await
                .is_empty(),
            "{name}: scoped REQ of Y"
        );
        assert_eq!(
            count_scoped(&state, &tenant, who, both.clone(), Some(vec![x.channel])).await,
            1,
            "{name}: scoped COUNT"
        );
        assert_eq!(
            count_scoped(&state, &tenant, who, by_d(y.channel), Some(vec![x.channel])).await,
            0,
            "{name}: scoped COUNT of Y"
        );
    }

    // Live: a new list for Y reaches the authority's unscoped subscription,
    // and not one limited to X.
    let mut scoped = live_reader_scoped(
        &state,
        &tenant,
        &authority,
        by_d(y.channel),
        Some(vec![x.channel]),
    )
    .await;
    let mut unscoped = live_reader_scoped(&state, &tenant, &authority, by_d(y.channel), None).await;
    publish(
        &state,
        &tenant,
        &authority,
        list(&tenant, y, t - 50, &[(&owner, "owner"), (&key(), "member")]),
    )
    .await
    .expect("a newer list");
    assert_eq!(live_events(&mut unscoped).await.len(), 1);
    assert!(live_events(&mut scoped).await.is_empty(), "scoped live");
}

/// The same bound holds for the requests and decisions of an authority channel
/// read outside it: the authority reads its channels' pending requests, and a
/// requester reads its own, with an unscoped token but not Y's with one limited
/// to X, over REQ (by `#h` and without), COUNT and live delivery.
/// Mutation: return the reads unnarrowed from `RequestReads::within_token_scope`
/// (or drop the call in the REQ handler, or in the COUNT handler) → the
/// matching path goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_scoped_token_reads_no_other_channels_requests_by_grant() {
    use super::authority_metadata_postgres_tests::{
        count_scoped, live_events, live_reader_scoped, req_ids_scoped,
    };
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-request-token").await;
    let (creator, authority, requester, member) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let owner = key();
    let t = now();
    let mut sealeds = Vec::new();
    let mut planted = Vec::new();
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
        let sealed = Sealed {
            authority: authority.clone(),
            creator: creator.clone(),
            channel,
        };
        publish(
            &state,
            &tenant,
            &authority,
            list(
                &tenant,
                &sealed,
                t - 100,
                &[(&owner, "owner"), (&member.public_key().to_hex(), "member")],
            ),
        )
        .await
        .expect("list");
        planted.push(plant_request(&state, &tenant, channel, &requester, 9021).await);
        sealeds.push(sealed);
    }
    let (x, y) = (sealeds[0].channel, sealeds[1].channel);
    let (x_req, y_req) = (planted[0].id.to_hex(), planted[1].id.to_hex());
    let kinds = [9000, 9001, 9021, 9022];
    let anywhere = serde_json::json!({"kinds": kinds});
    let named_y = serde_json::json!({"kinds": kinds, "#h": [y.to_string()]});
    // The authority reads its channels' pending requests, the requester its own.
    for (who, name) in [(&authority, "the authority"), (&requester, "a requester")] {
        let mut got = super::group_state_postgres_tests::req_event_ids(
            &state,
            &tenant,
            who,
            anywhere.clone(),
        )
        .await;
        got.sort();
        let mut both = vec![x_req.clone(), y_req.clone()];
        both.sort();
        assert_eq!(got, both, "{name}: unscoped REQ");
        assert_eq!(
            req_ids_scoped(&state, &tenant, who, anywhere.clone(), vec![x]).await,
            vec![x_req.clone()],
            "{name}: scoped REQ"
        );
        assert!(
            req_ids_scoped(&state, &tenant, who, named_y.clone(), vec![x])
                .await
                .is_empty(),
            "{name}: scoped REQ naming Y"
        );
        assert_eq!(
            count_scoped(&state, &tenant, who, anywhere.clone(), Some(vec![x])).await,
            1,
            "{name}: scoped COUNT"
        );
        assert_eq!(
            count_scoped(&state, &tenant, who, named_y.clone(), Some(vec![x])).await,
            0,
            "{name}: scoped COUNT naming Y"
        );
    }

    // Live: a new request in Y reaches the authority's unscoped subscription
    // and not one limited to X that names Y.
    let mut scoped =
        live_reader_scoped(&state, &tenant, &authority, named_y.clone(), Some(vec![x])).await;
    let mut unscoped = live_reader_scoped(&state, &tenant, &authority, named_y, None).await;
    let newcomer = Keys::generate();
    pending(
        send(
            &state,
            &tenant,
            &member,
            9000,
            y,
            &[&["p", &keyhex(&newcomer)]],
        )
        .await,
    );
    assert_eq!(live_events(&mut unscoped).await.len(), 1, "unscoped live");
    assert!(live_events(&mut scoped).await.is_empty(), "scoped live");
}

/// The same bound holds for the lists a channel keeps after its authority
/// handed it on: the incoming authority and a key the handoff list removed read
/// that list outside the channel, with an unscoped token but not Y's with one
/// limited to X, over REQ (by `#d` and by author) and COUNT.
/// Mutation: return the lists unnarrowed from `MemberListReads::within_token_scope`
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_scoped_token_reads_no_other_channels_handoff_list_by_grant() {
    use super::authority_metadata_postgres_tests::{count_scoped, req_ids_scoped};
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-handoff-token").await;
    let (creator, outgoing, incoming, dropped) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let hex = |k: &Keys| k.public_key().to_hex();
    let owner = key();
    let t = now();
    let mut channels = Vec::new();
    let mut handoffs = Vec::new();
    for _ in 0..2 {
        let channel = super::group_state_postgres_tests::create_channel(
            &state,
            &tenant,
            &creator,
            &[
                &["visibility", "private"],
                &["membership_authority", &hex(&outgoing)],
            ],
        )
        .await;
        let sealed = Sealed {
            authority: outgoing.clone(),
            creator: creator.clone(),
            channel,
        };
        publish(
            &state,
            &tenant,
            &outgoing,
            list(
                &tenant,
                &sealed,
                t - 100,
                &[(&owner, "owner"), (&hex(&dropped), "member")],
            ),
        )
        .await
        .expect("first list");
        let handoff = list_signed(
            &tenant,
            &sealed,
            &outgoing,
            t - 90,
            &[(&owner, "owner")],
            naming(&hex(&incoming)),
        );
        publish(&state, &tenant, &outgoing, handoff.clone())
            .await
            .expect("handoff");
        channels.push(channel);
        handoffs.push(handoff.id.to_hex());
    }
    let (x, y) = (channels[0], channels[1]);
    let by_d = serde_json::json!({"kinds": [39002], "#d": [x.to_string(), y.to_string()]});
    let by_author = serde_json::json!({"kinds": [39002], "authors": [hex(&outgoing)]});
    for (who, name) in [
        (&dropped, "a removed key"),
        (&incoming, "the incoming authority"),
    ] {
        let mut got =
            super::group_state_postgres_tests::req_event_ids(&state, &tenant, who, by_d.clone())
                .await;
        got.retain(|id| handoffs.contains(id));
        got.sort();
        let mut both = handoffs.clone();
        both.sort();
        assert_eq!(got, both, "{name}: unscoped reads both handoff lists");
        for filter in [by_d.clone(), by_author.clone()] {
            let scoped = req_ids_scoped(&state, &tenant, who, filter.clone(), vec![x]).await;
            assert!(scoped.contains(&handoffs[0]), "{name}: X's list, scoped");
            assert!(
                !scoped.contains(&handoffs[1]),
                "{name}: not Y's list, scoped ({filter})"
            );
        }
        // COUNT: what the scoped read returns for X, and nothing for Y.
        let x_only = serde_json::json!({"kinds": [39002], "#d": [x.to_string()]});
        let y_only = serde_json::json!({"kinds": [39002], "#d": [y.to_string()]});
        assert!(count_scoped(&state, &tenant, who, x_only, Some(vec![x])).await >= 1);
        assert_eq!(
            count_scoped(&state, &tenant, who, y_only, Some(vec![x])).await,
            0,
            "{name}: scoped COUNT of Y"
        );
    }
}
