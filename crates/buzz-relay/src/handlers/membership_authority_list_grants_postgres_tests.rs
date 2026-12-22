//! Postgres-backed tests for who reads a channel's member list (kind:39002)
//! without reading the channel (NIP-MA, "Who can read the list"): the grants
//! ride the reader's access read apart from its memberships, a removed reader's
//! is bound to the list that removed it, a filter's own `#h` narrows them, and
//! `#h` and `#d` authorize alike. Every read path is covered: REQ, COUNT,
//! `/query` and `/count`.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::Keys;
use uuid::Uuid;

use super::authority_metadata_postgres_tests::{count, http_read, req_ids};
use super::group_state_postgres_tests::{community, create_channel, req_event_ids, state};
use super::membership_authority_list_postgres_tests::{list, now, publish, sealed, Sealed};
use super::membership_authority_postgres_tests::with_flag;
use crate::state::AppState;

/// One read of `filter` as `who` over every path: REQ ids (none when the relay
/// refuses the request, as it does an explicit channel the reader may not
/// read), WS COUNT, `/query` ids and `/count`, each sorted, so a test can
/// compare paths.
async fn every_path(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    who: &Keys,
    filter: serde_json::Value,
) -> (Vec<String>, u64, Vec<String>, u64) {
    let mut over_req = req_ids(state, tenant, who, filter.clone()).await;
    over_req.sort();
    let counted = count(state, tenant, who, filter.clone()).await;
    let (over_query, over_count) = http_read(state, tenant, who, filter).await;
    (over_req, counted, over_query, over_count)
}

fn hex(keys: &Keys) -> String {
    keys.public_key().to_hex()
}

/// A reader removed by one list never reads a replacement list, whether its
/// cached grant still says it may read that channel's lists or not: the grant
/// is bound to the event that removed it. Nothing drops the reader's cached
/// entry when a later list changes someone else, so the stale grant is what
/// is tested. The channel's authority reads the current list throughout.
/// Mutation: match the grant on the channel alone (drop the `id = ANY(..)` arm
/// of `push_channel_scope` for removed readers) → the replacement list is
/// returned to the removed reader on every path (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_replacement_list_is_never_returned_to_the_reader_the_earlier_one_removed() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-grants-replacement").await;
    let channel = sealed(&state, &tenant).await;
    let (owner, reader, other) = (Keys::generate(), Keys::generate(), Keys::generate());
    let t = now();
    publish(
        &state,
        &tenant,
        &channel.authority,
        list(
            &tenant,
            &channel,
            t - 100,
            &[(&hex(&owner), "owner"), (&hex(&reader), "member")],
        ),
    )
    .await
    .expect("first list");
    let removing = list(&tenant, &channel, t - 50, &[(&hex(&owner), "owner")]);
    publish(&state, &tenant, &channel.authority, removing.clone())
        .await
        .expect("the list that removes the reader");
    let cid = channel.channel.to_string();
    let filters = [
        serde_json::json!({"kinds": [39002]}),
        serde_json::json!({"kinds": [39002], "#d": [cid]}),
        serde_json::json!({"kinds": [39002], "#h": [cid]}),
    ];
    // The reader reads the list that removed it, and that warms its entry.
    for filter in &filters {
        assert_eq!(
            every_path(&state, &tenant, &reader, filter.clone()).await,
            (vec![removing.id.to_hex()], 1, vec![removing.id.to_hex()], 1),
            "before the replacement: {filter}"
        );
    }
    let key = (tenant.community(), reader.public_key().to_bytes().to_vec());
    assert!(
        state.member_channels_cache.get(&key).is_some(),
        "the reader's access, with its grant, is cached"
    );

    // A replacement list that changes only someone else: the reader's entry is
    // not dropped, and its grant still names the list that removed it.
    let replacement = list(
        &tenant,
        &channel,
        t - 10,
        &[(&hex(&owner), "owner"), (&hex(&other), "member")],
    );
    publish(&state, &tenant, &channel.authority, replacement.clone())
        .await
        .expect("the replacement list");
    assert!(
        state.member_channels_cache.get(&key).is_some(),
        "the replacement left the reader's cached grant in place"
    );
    for filter in &filters {
        assert_eq!(
            every_path(&state, &tenant, &reader, filter.clone()).await,
            (vec![], 0, vec![], 0),
            "the removed reader reads no replacement list: {filter}"
        );
        assert_eq!(
            every_path(&state, &tenant, &channel.authority, filter.clone()).await,
            (
                vec![replacement.id.to_hex()],
                1,
                vec![replacement.id.to_hex()],
                1
            ),
            "the authority reads the current list: {filter}"
        );
    }
}

/// A reader's cached access can predate a list grant (a channel created, or a
/// handoff made, on another pod). A read that names the channel asks the
/// database in its named lookup, which brings the list grant with it, so the
/// list is found on every path whatever the cache says. A read that names no
/// channel, or whose filters read neither kind:39000 nor kind:39002, asks for no
/// grants (paging an unlisted open channel asks the writer for the channel
/// alone).
/// Mutation: look the grants up only for a filter that reads kind:39000 (drop
/// `filter_reads_member_lists` from the choice of lookup in
/// `readable_named_only_channels_for_filters`) → the named list read is empty
/// (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_behind_a_cached_miss_is_found_by_a_read_that_names_its_channel() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-grants-miss").await;
    let channel = sealed(&state, &tenant).await;
    let owner = Keys::generate();
    let first = list(&tenant, &channel, now() - 50, &[(&hex(&owner), "owner")]);
    publish(&state, &tenant, &channel.authority, first.clone())
        .await
        .expect("the list");
    let key = (
        tenant.community(),
        channel.authority.public_key().to_bytes().to_vec(),
    );
    let cid = channel.channel.to_string();
    for filter in [
        serde_json::json!({"kinds": [39002], "#d": [cid]}),
        serde_json::json!({"kinds": [39002], "#h": [cid]}),
    ] {
        // The authority's cached access holds no grant, as one that predates it.
        state.seed_member_channels(key.clone(), Default::default());
        assert_eq!(
            every_path(&state, &tenant, &channel.authority, filter.clone()).await,
            (vec![first.id.to_hex()], 1, vec![first.id.to_hex()], 1),
            "{filter}"
        );
    }
}

/// A filter that names channels with `#h` reads the list grants of those only:
/// a grant of a channel it did not name neither counts nor takes a page slot.
/// The reader is the authority of one channel and was removed from another;
/// naming its own member channel and the first, it gets those two lists and not
/// the third's, newer though that is, with a `limit` that would otherwise be
/// spent on it.
/// Mutation: copy every list grant into the query (drop the `#h` narrowing in
/// `grant_member_lists`) → the other channel's list counts and takes a slot
/// (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_multi_h_filter_reads_only_the_lists_it_names() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-grants-narrow").await;
    let (owner, reader, creator) = (Keys::generate(), Keys::generate(), Keys::generate());
    let t = now();

    // Y: the reader is its authority.
    let y = create_channel(
        &state,
        &tenant,
        &creator,
        &[
            &["visibility", "private"],
            &["membership_authority", &hex(&reader)],
        ],
    )
    .await;
    let y = Sealed {
        authority: reader.clone(),
        creator: creator.clone(),
        channel: y,
    };
    let y_list = list(&tenant, &y, t - 100, &[(&hex(&owner), "owner")]);
    publish(&state, &tenant, &reader, y_list.clone())
        .await
        .expect("Y's list");
    // M: an ordinary channel the reader owns, with the relay's own roster.
    let m = create_channel(&state, &tenant, &reader, &[&["visibility", "private"]]).await;
    // X: the reader was removed from it, by a list newer than the others.
    let x = sealed(&state, &tenant).await;
    publish(
        &state,
        &tenant,
        &x.authority,
        list(
            &tenant,
            &x,
            t - 90,
            &[(&hex(&owner), "owner"), (&hex(&reader), "member")],
        ),
    )
    .await
    .expect("X's first list");
    let x_list = list(&tenant, &x, t - 5, &[(&hex(&owner), "owner")]);
    publish(&state, &tenant, &x.authority, x_list.clone())
        .await
        .expect("X's list, removing the reader");

    // Control: unnamed, the reader reads X's list too.
    let (unnamed, _) = http_read(
        &state,
        &tenant,
        &reader,
        serde_json::json!({"kinds": [39002]}),
    )
    .await;
    assert!(unnamed.contains(&x_list.id.to_hex()), "{unnamed:?}");

    let m_roster = {
        let ids = req_event_ids(
            &state,
            &tenant,
            &reader,
            serde_json::json!({"kinds": [39002], "#d": [m.to_string()]}),
        )
        .await;
        assert_eq!(ids.len(), 1, "M's roster");
        ids[0].clone()
    };
    let mut expected = vec![y_list.id.to_hex(), m_roster];
    expected.sort();
    for filter in [
        serde_json::json!({"kinds": [39002], "#h": [y.channel.to_string(), m.to_string()]}),
        serde_json::json!({
            "kinds": [39002], "#h": [y.channel.to_string(), m.to_string()], "limit": 2
        }),
    ] {
        let (over_req, counted, over_query, over_count) =
            every_path(&state, &tenant, &reader, filter.clone()).await;
        assert_eq!(over_req, expected, "REQ {filter}");
        assert_eq!(over_query, expected, "/query {filter}");
        assert_eq!(counted, 2, "COUNT {filter}");
        assert_eq!(over_count, 2, "/count {filter}");
    }
}

/// `#h` and `#d` authorize a granted list alike: the channel's authority and
/// the reader its list removed get the same answer from an explicit `#h` as
/// from an explicit `#d`, over every path, where an explicit `#h` was refused
/// before the grants were known. A key with no grant gets nothing from either.
/// Mutation: leave the list grants out of `Grants::covers` → the explicit `#h`
/// reads are refused or skipped while `#d` still answers (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn explicit_h_and_d_read_a_granted_list_alike() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-grants-h-d").await;
    let channel = sealed(&state, &tenant).await;
    let (owner, reader, stranger) = (Keys::generate(), Keys::generate(), Keys::generate());
    let t = now();
    publish(
        &state,
        &tenant,
        &channel.authority,
        list(
            &tenant,
            &channel,
            t - 100,
            &[(&hex(&owner), "owner"), (&hex(&reader), "member")],
        ),
    )
    .await
    .expect("first list");
    let current = list(&tenant, &channel, t - 50, &[(&hex(&owner), "owner")]);
    publish(&state, &tenant, &channel.authority, current.clone())
        .await
        .expect("the removing list");
    let cid = channel.channel.to_string();
    let id = current.id.to_hex();
    for (who, name, reads) in [
        (&channel.authority, "the authority", true),
        (&reader, "the removed reader", true),
        (&stranger, "a stranger", false),
    ] {
        let expected = if reads {
            (vec![id.clone()], 1, vec![id.clone()], 1)
        } else {
            (vec![], 0, vec![], 0)
        };
        for tag in ["#h", "#d"] {
            let filter = serde_json::json!({"kinds": [39002], tag: [cid]});
            assert_eq!(
                every_path(&state, &tenant, who, filter.clone()).await,
                expected,
                "{name}: {filter}"
            );
        }
    }
    let _: Uuid = channel.channel;
}

/// `/query` and `/count` as a key admitted only as the channel's named
/// authority: the ids of the rows and the count, `None` when the relay refuses.
async fn authority_only_http(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    who: &Keys,
    filter: serde_json::Value,
) -> (Option<Vec<String>>, Option<u64>) {
    let filters = serde_json::json!([filter]);
    let rows = crate::api::bridge::query_member_events_as_authority(
        state,
        tenant,
        who.public_key(),
        &filters,
    )
    .await
    .ok()
    .map(|rows| {
        let mut ids: Vec<String> = rows
            .iter()
            .map(|row| row["id"].as_str().expect("id").to_owned())
            .collect();
        ids.sort();
        ids
    });
    let counted = crate::api::bridge::count_member_events_as_authority(
        state,
        tenant,
        who.public_key(),
        &filters,
    )
    .await
    .ok();
    (rows, counted)
}

/// A key admitted only as a channel's named authority has no channel access of
/// its own, and its grants are looked up before that access is dropped, as on
/// the WebSocket paths. So a list grant the named lookup finds counts even
/// where the cached access predates the channel, and a channel the key is no
/// longer the authority of serves it nothing from a cached grant, on `/query`
/// and `/count` alike.
/// Mutation: drop the authority-only key's `named_only` access before the
/// grants are resolved (the old order of `query_member_events` and
/// `count_member_events`) → the first read finds nothing (RED). The second
/// half is also held by the read itself, which matches a grant against the
/// channel's current authority, so it is a guard on the outcome rather than on
/// the order.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_authority_only_http_read_takes_the_named_lookups_grants_not_the_caches() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-grants-http-order").await;
    let channel = sealed(&state, &tenant).await;
    let owner = Keys::generate();
    let current = list(&tenant, &channel, now() - 50, &[(&hex(&owner), "owner")]);
    publish(&state, &tenant, &channel.authority, current.clone())
        .await
        .expect("the list");
    let key = (
        tenant.community(),
        channel.authority.public_key().to_bytes().to_vec(),
    );
    let by_d = serde_json::json!({"kinds": [39002], "#d": [channel.channel.to_string()]});
    let id = current.id.to_hex();

    // The cached access predates the channel: no grant in it.
    state.seed_member_channels(key.clone(), Default::default());
    assert_eq!(
        authority_only_http(&state, &tenant, &channel.authority, by_d.clone()).await,
        (Some(vec![id.clone()]), Some(1)),
        "the named lookup's grant is used"
    );

    // The cache now holds the grant, and the channel moves to another
    // authority behind it (a handoff made on another pod): the key is no
    // longer its authority, and the cached grant must not be served.
    state.member_channels_cache.invalidate(&key);
    let cached = state
        .get_channel_access_cached(tenant.community(), &key.1)
        .await
        .expect("access");
    assert!(!cached.list_grants().is_empty(), "the grant is cached");
    sqlx::query(
        "UPDATE channels SET membership_authority = $3 WHERE community_id = $1 AND id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel.channel)
    .bind(Keys::generate().public_key().to_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("the channel changes authority");
    let (rows, counted) =
        authority_only_http(&state, &tenant, &channel.authority, by_d.clone()).await;
    assert!(
        rows.is_none_or(|rows| rows.is_empty()),
        "the revoked grant serves no list on /query"
    );
    assert!(
        counted.is_none_or(|counted| counted == 0),
        "the revoked grant counts no list on /count"
    );
}
