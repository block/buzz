//! Postgres-backed tests for which member list (kind:39002, NIP-MA) a query
//! that names no author is served: only the channel's current one, over history
//! and live. A query that names `authors` reads those signers' lists, so the
//! chain behind the current list stays reachable.

use nostr::Keys;

use super::authority_metadata_postgres_tests::live_reader;
use super::group_state_postgres_tests::{community, req_event_ids, state};
use super::membership_authority_list_postgres_tests::{
    list_signed, live_frames, naming, now, publish, sealed,
};
use super::membership_authority_postgres_tests::with_flag;

/// A handoff from A to B, then B's own list: before B publishes, the handoff
/// list is the current one; after, B's. A `#d` read returns that one list. A
/// `#p` read returns it only if it names the key, not an older list that
/// does. With the current list taken down a read returns nothing, never an
/// older list. `authors` reads the signers' lists, the chain included. A
/// subscription that names no author is sent only the current list live, and
/// one that names authors is sent any.
/// Mutation: drop `push_current_list_only` from the query builders, or the gate
/// in `check_channel_fanout_access` → the extra lists come back (RED); fall back
/// to the newest remaining list when the current one is taken down → the
/// taken-down read is not empty (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_read_that_names_no_author_is_served_the_current_list_only() {
    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-current-list").await;
    let channel = sealed(&on, &tenant).await;
    let (owner, member, next) = (Keys::generate(), Keys::generate(), Keys::generate());
    let (owner_hex, member_hex, next_hex) = (
        owner.public_key().to_hex(),
        member.public_key().to_hex(),
        next.public_key().to_hex(),
    );
    let t = now();
    let cid = channel.channel.to_string();
    let by_d = serde_json::json!({"kinds": [39002], "#d": [cid]});

    let first = list_signed(
        &tenant,
        &channel,
        &channel.authority,
        t - 100,
        &[(&owner_hex, "owner"), (&member_hex, "member")],
        |_| {},
    );
    publish(&on, &tenant, &channel.authority, first.clone())
        .await
        .expect("the first list");
    let handoff = list_signed(
        &tenant,
        &channel,
        &channel.authority,
        t - 90,
        &[(&owner_hex, "owner"), (&member_hex, "member")],
        naming(&next_hex),
    );
    publish(&on, &tenant, &channel.authority, handoff.clone())
        .await
        .expect("the handoff");
    let ids = |event: &nostr::Event| event.id.to_hex();

    // Before the new authority publishes: the handoff list, alone.
    assert_eq!(
        req_event_ids(&on, &tenant, &owner, by_d.clone()).await,
        vec![ids(&handoff)],
        "the handoff list is current"
    );

    // The new authority's list drops `member`.
    let second = list_signed(
        &tenant,
        &channel,
        &next,
        t - 50,
        &[(&owner_hex, "owner")],
        |_| {},
    );
    // Live, a subscription without authors and one with them.
    let mut plain = live_reader(&on, &tenant, &owner, by_d.clone()).await;
    let mut chain = live_reader(
        &on,
        &tenant,
        &owner,
        serde_json::json!({"kinds": [39002], "#d": [cid], "authors": [
            channel.authority.public_key().to_hex(), next_hex
        ]}),
    )
    .await;
    publish(&on, &tenant, &next, second.clone())
        .await
        .expect("the new authority's list");
    assert_eq!(
        req_event_ids(&on, &tenant, &owner, by_d.clone()).await,
        vec![ids(&second)],
        "one list, the new authority's"
    );
    let frame = |event: &nostr::Event| ("EVENT".to_owned(), ids(event));
    assert_eq!(live_frames(&mut plain).await, vec![frame(&second)]);
    assert_eq!(live_frames(&mut chain).await, vec![frame(&second)]);
    // The handoff list is delivered again (a replay of an earlier list): only
    // the subscription that names authors is sent it.
    let stored = buzz_core::StoredEvent::new(handoff.clone(), Some(channel.channel));
    super::event::deliver_persistent_event(
        &tenant,
        &on,
        &stored,
        39002,
        &channel.authority.public_key().to_hex(),
    )
    .await;
    assert!(
        live_frames(&mut plain).await.is_empty(),
        "not the current list"
    );
    assert_eq!(live_frames(&mut chain).await, vec![frame(&handoff)]);

    // `#p`: the key the current list names, and the key only an older one does.
    let by_p = |who: &str| serde_json::json!({"kinds": [39002], "#d": [cid], "#p": [who]});
    assert_eq!(
        req_event_ids(&on, &tenant, &owner, by_p(&owner_hex)).await,
        vec![ids(&second)]
    );
    assert!(
        req_event_ids(&on, &tenant, &owner, by_p(&member_hex))
            .await
            .is_empty(),
        "the removed key is named only by a list that is not current"
    );
    // `authors` reads the chain.
    let mut by_authors = req_event_ids(
        &on,
        &tenant,
        &owner,
        serde_json::json!({"kinds": [39002], "#d": [cid], "authors": [
            channel.authority.public_key().to_hex(), next_hex
        ]}),
    )
    .await;
    by_authors.sort();
    let mut chain_ids = vec![ids(&handoff), ids(&second)];
    chain_ids.sort();
    assert_eq!(by_authors, chain_ids);
    assert_eq!(
        req_event_ids(
            &on,
            &tenant,
            &owner,
            serde_json::json!({"kinds": [39002], "#d": [cid], "authors": [
                channel.authority.public_key().to_hex()
            ]}),
        )
        .await,
        vec![ids(&handoff)]
    );

    // The current list taken down: nothing, not the handoff list behind it.
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(second.id.as_bytes().as_slice())
        .execute(on.db.pool())
        .await
        .expect("take down");
    assert!(
        req_event_ids(&on, &tenant, &owner, by_d.clone())
            .await
            .is_empty(),
        "no fallback to an older list"
    );
}
