//! Postgres-backed tests for what a key that is no community member but is a
//! channel's named membership authority may do with membership requests in a
//! members-only community (NIP-MA): read its channels' pending requests and
//! publish its decisions on them, and nothing beyond.

use nostr::{EventBuilder, Keys, Kind, Tag};

use super::group_state_postgres_tests::{community, state};
use super::membership_authority_authority_only_postgres_tests::{
    authenticate, authority_channel, count_on, members_only, publish_on, req_on,
};
use super::membership_authority_postgres_tests::with_flag;
use super::membership_request_postgres_tests::plant_request;

const REQUEST_KINDS: [u32; 4] = [9000, 9001, 9021, 9022];

/// A non-member named authority reads its own channels' pending requests over
/// REQ and COUNT, and publishes its decisions on them, in private and open
/// channels; it can't decide another authority's request, can't publish a
/// message or an add in its own channel, can't read another kind or the
/// requests it sent or is named in elsewhere, and a read naming another
/// channel serves nothing of it.
/// Mutation: drop kind:9023 from `authority_only_may_write` → the decision is
/// refused (RED); drop the request kinds from `authority_only_may_read` → the
/// read is refused (RED); keep `involved_in` for it → the request it sent in
/// another channel is served (RED); drop the guard from ingest, REQ or COUNT
/// → the message, the add or the kind:9 read goes through (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_non_member_authority_reads_its_pending_requests_and_decides_them() {
    let state = members_only(&with_flag(&state().await, true));
    let tenant = community(&state, "authority-only-requests").await;
    let (creator, authority, other, requester) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let private = authority_channel(&state, &tenant, &creator, &authority, "private").await;
    let open = authority_channel(&state, &tenant, &creator, &authority, "open").await;
    let foreign = authority_channel(&state, &tenant, &creator, &other, "private").await;
    let sent_elsewhere = authority_channel(&state, &tenant, &creator, &other, "private").await;
    let in_private = plant_request(&state, &tenant, private.channel, &requester, 9021).await;
    let in_open = plant_request(&state, &tenant, open.channel, &requester, 9021).await;
    let in_foreign = plant_request(&state, &tenant, foreign.channel, &requester, 9021).await;
    // A request the authority itself sent to another authority's channel.
    let own_elsewhere =
        plant_request(&state, &tenant, sent_elsewhere.channel, &authority, 9021).await;

    let (conn, ok, mut rx) = authenticate(&state, &tenant, &authority).await;
    assert!(ok, "the named authority is admitted");

    // Reads.
    let pending = serde_json::json!({"kinds": REQUEST_KINDS});
    let mut expected = vec![in_private.id.to_hex(), in_open.id.to_hex()];
    expected.sort();
    assert_eq!(
        req_on(&state, &conn, &mut rx, pending.clone())
            .await
            .expect("pending requests"),
        expected,
        "its channels' pending requests, nobody else's and none it sent"
    );
    assert_eq!(
        count_on(&state, &conn, &mut rx, pending.clone())
            .await
            .expect("count"),
        2
    );
    for (name, channel) in [("foreign", &foreign), ("sent", &sent_elsewhere)] {
        let named =
            serde_json::json!({"kinds": REQUEST_KINDS, "#h": [channel.channel.to_string()]});
        let served = req_on(&state, &conn, &mut rx, named.clone()).await;
        assert!(
            served.as_ref().map_or(true, |ids| ids.is_empty()),
            "{name}: {served:?}"
        );
        assert!(count_on(&state, &conn, &mut rx, named)
            .await
            .map_or(true, |n| n == 0));
    }
    for filter in [
        serde_json::json!({"kinds": [9], "#h": [open.channel.to_string()]}),
        serde_json::json!({"kinds": [9021, 9], "#h": [open.channel.to_string()]}),
    ] {
        let served = req_on(&state, &conn, &mut rx, filter.clone()).await;
        assert!(served.is_err(), "{filter}: {served:?}");
    }

    // Decisions: its own channels' requests, private and open.
    let decide = |signer: &Keys,
                  channel: &super::membership_authority_list_postgres_tests::Sealed,
                  request: &nostr::Event,
                  verdict: &str| {
        EventBuilder::new(Kind::Custom(9023), "no")
            .tags([
                Tag::parse(["h", &channel.channel.to_string()]).expect("h"),
                Tag::parse(["e", &request.id.to_hex(), "", "request"]).expect("e"),
                Tag::parse(["p", &request.pubkey.to_hex(), "", verdict]).expect("p"),
            ])
            .sign_with_keys(signer)
            .expect("sign decision")
    };
    let mut own_decisions = Vec::new();
    for (channel, request) in [(&private, &in_private), (&open, &in_open)] {
        let decision = decide(&authority, channel, request, "declined");
        own_decisions.push(decision.id.to_hex());
        let result = publish_on(&state, &tenant, &conn, decision).await;
        assert!(result.is_ok(), "decision in its own channel: {result:?}");
    }
    let own_decision_in_private = own_decisions[0].clone();
    own_decisions.sort();
    // Not another authority's request, whatever channel it names.
    let result = publish_on(
        &state,
        &tenant,
        &conn,
        decide(&authority, &foreign, &in_foreign, "declined"),
    )
    .await;
    assert!(result.is_err(), "another authority's request: {result:?}");
    // The settled requests are no longer pending.
    assert_eq!(
        req_on(&state, &conn, &mut rx, pending)
            .await
            .expect("pending"),
        Vec::<String>::new()
    );

    // The other authority settles the request this one sent to its channel:
    // a decision that names this key, in a channel this key is no authority of.
    let (other_conn, other_ok, _other_rx) = authenticate(&state, &tenant, &other).await;
    assert!(other_ok, "the other named authority is admitted");
    let naming_me = decide(&other, &sent_elsewhere, &own_elsewhere, "declined");
    let result = publish_on(&state, &tenant, &other_conn, naming_me.clone()).await;
    assert!(
        result.is_ok(),
        "the other authority's own decision: {result:?}"
    );

    // It reads back the decisions it signed in its own channels, and only
    // those, with or without naming itself as the author: over REQ, COUNT,
    // `/query` and `/count`. A spec-following filter with no `authors`, or
    // one scoped by `#h`, gets exactly its own; nobody else's reach it,
    // including the decision above that names it.
    let me = authority.public_key().to_hex();
    let someone_else = Keys::generate().public_key().to_hex();
    let own = serde_json::json!({"kinds": [9023], "authors": [me]});
    let unscoped = serde_json::json!({"kinds": [9023]});
    let in_private_only = serde_json::json!({"kinds": [9023], "#h": [private.channel.to_string()]});
    let query_ids = |filter: serde_json::Value| {
        let (state, tenant, key) = (&state, &tenant, authority.public_key());
        async move {
            let mut ids: Vec<String> = crate::api::bridge::query_member_events_as_authority(
                state,
                tenant,
                key,
                &serde_json::json!([filter]),
            )
            .await
            .expect("/query")
            .iter()
            .map(|row| row["id"].as_str().expect("id").to_owned())
            .collect();
            ids.sort();
            ids
        }
    };
    for (filter, expected) in [
        (own.clone(), own_decisions.clone()),
        (unscoped.clone(), own_decisions.clone()),
        (
            in_private_only.clone(),
            own_decisions
                .iter()
                .filter(|id| **id == own_decision_in_private)
                .cloned()
                .collect(),
        ),
    ] {
        assert_eq!(
            req_on(&state, &conn, &mut rx, filter.clone())
                .await
                .expect("REQ"),
            expected,
            "REQ {filter}"
        );
        assert_eq!(
            count_on(&state, &conn, &mut rx, filter.clone())
                .await
                .expect("COUNT"),
            expected.len() as u64,
            "COUNT {filter}"
        );
        assert_eq!(query_ids(filter.clone()).await, expected, "/query {filter}");
        assert_eq!(
            crate::api::bridge::count_member_events_as_authority(
                &state,
                &tenant,
                authority.public_key(),
                &serde_json::json!([filter.clone()]),
            )
            .await
            .expect("/count"),
            expected.len() as u64,
            "/count {filter}"
        );
    }
    assert!(
        !own_decisions.contains(&naming_me.id.to_hex()),
        "the decision naming it is another key's"
    );
    // Another key as the author: nothing of it, though the filter is allowed.
    for filter in [
        serde_json::json!({"kinds": [9023], "authors": [someone_else]}),
        serde_json::json!({"kinds": [9023], "authors": [other.public_key().to_hex()]}),
    ] {
        assert_eq!(
            req_on(&state, &conn, &mut rx, filter.clone())
                .await
                .expect("REQ"),
            Vec::<String>::new(),
            "{filter}"
        );
        assert_eq!(
            count_on(&state, &conn, &mut rx, filter.clone())
                .await
                .expect("COUNT"),
            0,
            "{filter}: COUNT"
        );
        assert!(
            query_ids(filter.clone()).await.is_empty(),
            "/query {filter}"
        );
    }
    let mixed = serde_json::json!({"kinds": [9023], "authors": [me, someone_else]});
    assert_eq!(
        req_on(&state, &conn, &mut rx, mixed).await.expect("REQ"),
        own_decisions,
        "its own decisions among several authors"
    );
    // A channel of another authority serves none of it, however it is refused.
    for channel in [&foreign, &sent_elsewhere] {
        let filter = serde_json::json!({"kinds": [9023], "#h": [channel.channel.to_string()]});
        let served = req_on(&state, &conn, &mut rx, filter.clone()).await;
        assert!(
            served.as_ref().map_or(true, |ids| ids.is_empty()),
            "{filter}: {served:?}"
        );
        assert!(count_on(&state, &conn, &mut rx, filter)
            .await
            .map_or(true, |n| n == 0));
    }
    // Another kind beside the decisions is still refused whole.
    for filter in [
        serde_json::json!({"kinds": [9023, 9], "#h": [open.channel.to_string()]}),
        serde_json::json!({"kinds": [9]}),
    ] {
        assert!(
            req_on(&state, &conn, &mut rx, filter.clone())
                .await
                .is_err(),
            "{filter}"
        );
    }
    let one_channel = serde_json::json!(
        {"kinds": [9023], "authors": [me], "#h": [private.channel.to_string()]}
    );
    assert_eq!(
        req_on(&state, &conn, &mut rx, one_channel)
            .await
            .expect("one channel")
            .len(),
        1
    );
    // A decision of another authority's channel is none of its.
    let foreign_filter = serde_json::json!(
        {"kinds": [9023], "authors": [me], "#h": [foreign.channel.to_string()]}
    );
    let served = req_on(&state, &conn, &mut rx, foreign_filter).await;
    assert!(
        served.as_ref().map_or(true, |ids| ids.is_empty()),
        "{served:?}"
    );

    // Nothing else in its own channel: a message, an add.
    for (kind, channel) in [(9u16, &private), (9000, &open)] {
        let mut tags = vec![Tag::parse(["h", &channel.channel.to_string()]).expect("h")];
        if kind == 9000 {
            tags.push(Tag::parse(["p", &Keys::generate().public_key().to_hex()]).expect("p"));
        }
        let event = EventBuilder::new(Kind::Custom(kind), "x")
            .tags(tags)
            .sign_with_keys(&authority)
            .expect("sign");
        let result = publish_on(&state, &tenant, &conn, event).await;
        assert!(
            result
                .as_ref()
                .is_err_and(|e| e.contains("not a relay member")),
            "kind {kind}: {result:?}"
        );
    }
}
