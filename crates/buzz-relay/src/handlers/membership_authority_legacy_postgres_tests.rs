//! Postgres-backed tests for the lists a relay kept before it recorded who may
//! not read them (NIP-MA): such a row has no `removed` or `blocked` keys, and
//! the reader must not take that for "nobody is blocked".

use nostr::Keys;

use super::group_state_postgres_tests::{community, req_event_ids, state};
use super::membership_authority_list_postgres_tests::{list_signed, naming, now, publish, sealed};
use super::membership_authority_postgres_tests::with_flag;

/// A list recorded without its reader metadata (`readers_known` false, `removed`
/// and `blocked` empty, as a relay that stored only the key set left it) is read
/// as that relay read it: through the channel's membership rows. A writer the
/// list kept is no reader, a non-writer it removed reads it, and so does the
/// incoming authority; the answers are the ones a row recorded in full gives.
/// Mutation: read `blocked` as authoritative for an unrecorded row (drop the
/// `NOT h.readers_known` arms in `MEMBER_LIST_GRANTS_SQL`) → the writer reads
/// it → RED; drop the `readers_known` marker from the INSERT of `record_list` →
/// the recorded half reads through the fallback → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_row_without_reader_metadata_is_read_through_the_membership_rows() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-legacy-rows").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, writer, dropped, incoming, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let hex = |k: &Keys| k.public_key().to_hex();
    let t = now();
    publish(
        &state,
        &tenant,
        &sealed.authority,
        super::membership_authority_list_postgres_tests::list(
            &tenant,
            &sealed,
            t - 100,
            &[
                (&hex(&owner), "owner"),
                (&hex(&writer), "writer"),
                (&hex(&dropped), "member"),
            ],
        ),
    )
    .await
    .expect("first list");
    // The handoff keeps the writer and drops the member; its row is kept.
    let handoff = list_signed(
        &tenant,
        &sealed,
        &sealed.authority,
        t - 90,
        &[(&hex(&owner), "owner"), (&hex(&writer), "writer")],
        naming(&hex(&incoming)),
    );
    publish(&state, &tenant, &sealed.authority, handoff.clone())
        .await
        .expect("handoff");
    let channel = sealed.channel;
    let id = handoff.id.to_hex();
    let reads = |who: &Keys| {
        let (state, tenant, who) = (state.clone(), tenant.clone(), who.clone());
        let id = id.clone();
        async move {
            req_event_ids(
                &state,
                &tenant,
                &who,
                serde_json::json!({"kinds": [39002], "#d": [channel.to_string()]}),
            )
            .await
            .contains(&id)
        }
    };
    let answers = || async {
        vec![
            reads(&incoming).await,
            reads(&dropped).await,
            reads(&writer).await,
            reads(&sealed.authority).await,
            reads(&stranger).await,
        ]
    };
    // Recorded in full.
    let expected = vec![true, true, false, false, false];
    assert_eq!(answers().await, expected, "a row recorded in full");

    // The same row as an older relay left it.
    sqlx::query(
        "UPDATE membership_authority_lists SET readers_known = FALSE, removed = '{}', \
         blocked = '{}' WHERE community_id = $1 AND channel_id = $2 AND list_id = $3",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(handoff.id.as_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("make the row an old one");
    assert_eq!(
        answers().await,
        expected,
        "an old row is read through the membership rows"
    );
}
