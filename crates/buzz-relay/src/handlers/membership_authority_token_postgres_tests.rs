//! Postgres-backed tests for how a channel-scoped token meets the extra reads
//! NIP-MA gives a channel's authority and the keys its list removed.

use nostr::Keys;
use uuid::Uuid;

use super::group_state_postgres_tests::{community, state};
use super::membership_authority_list_postgres_tests::{key, list, lists_of, now, publish, Sealed};
use super::membership_authority_postgres_tests::with_flag;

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
