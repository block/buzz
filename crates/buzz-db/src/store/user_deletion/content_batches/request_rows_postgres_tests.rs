use super::scrub_postgres_tests::{options, setup};
use super::*;
use crate::user_deletion::ExecutionMode;
use crate::Scope;
use nostr::{EventBuilder, Keys, Kind};

/// A request in the channel, stored with its row as the relay stores it.
async fn request(
    db: &crate::Db,
    community: crate::CommunityId,
    channel: Uuid,
    author: &Keys,
    kind: u16,
    decision: Option<&nostr::Event>,
) -> nostr::Event {
    let event = EventBuilder::new(Kind::Custom(kind), "")
        .tags([nostr::Tag::parse(["h", &channel.to_string()]).unwrap()])
        .sign_with_keys(author)
        .unwrap();
    db.insert_event(Scope::Channel(community, channel), &event)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO membership_authority_requests \
         (community_id, channel_id, request_id, pubkey, after_seq, decision_id) \
         VALUES ($1, $2, $3, $4, 0, $5)",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(event.id.as_bytes().as_slice())
    .bind(author.public_key().as_bytes().as_slice())
    .bind(decision.map(|d| d.id.as_bytes().to_vec()))
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO membership_authority_request_events (community_id, request_id) VALUES ($1, $2)",
    )
    .bind(community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .execute(db.pool())
    .await
    .unwrap();
    event
}

async fn rows_of(db: &crate::Db, community: crate::CommunityId) -> Vec<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT request_id FROM membership_authority_requests WHERE community_id = $1 \
         ORDER BY request_id",
    )
    .bind(community.as_uuid())
    .fetch_all(db.pool())
    .await
    .unwrap()
}

/// Deleting an account removes the requests it sent, of all four kinds,
/// pending or decided, and their rows (NIP-MA). A kind:9000 or 9001 is a
/// content kind only where it is a request, so one with no row (a channel
/// command in an ordinary channel) stays, and so does another key's request.
/// The decision that settled a request stays. Profile cleanup's rerun sees a
/// lone request as content left to delete.
/// Mutation: drop the request arm of `content_selected!` → RED (the 9000 and
/// 9001 requests and their rows outlive the account).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_an_account_removes_its_requests_and_keeps_the_decisions() {
    let (db, c, channel, alice, bob) = setup().await;
    let authority = Keys::generate();
    let decision = EventBuilder::new(Kind::Custom(9023), "")
        .tags([nostr::Tag::parse(["h", &channel.to_string()]).unwrap()])
        .sign_with_keys(&authority)
        .unwrap();
    db.insert_event(Scope::Channel(c, channel), &decision)
        .await
        .unwrap();
    let join = request(&db, c, channel, &alice, 9021, None).await;
    let leave = request(&db, c, channel, &alice, 9022, Some(&decision)).await;
    let put = request(&db, c, channel, &alice, 9000, None).await;
    let remove = request(&db, c, channel, &alice, 9001, Some(&decision)).await;
    let others_put = request(&db, c, channel, &bob, 9000, None).await;
    let others_join = request(&db, c, channel, &bob, 9021, None).await;
    // A channel command in an ordinary channel has no request row.
    let command = EventBuilder::new(Kind::Custom(9000), "")
        .tags([
            nostr::Tag::parse(["h", &channel.to_string()]).unwrap(),
            nostr::Tag::parse(["p", &bob.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(&alice)
        .unwrap();
    db.insert_event(Scope::Channel(c, channel), &command)
        .await
        .unwrap();

    let targets = vec![alice.public_key().as_bytes().to_vec()];
    let alice_remains = |db: &crate::Db| {
        let (db, targets) = (db.clone(), targets.clone());
        async move {
            let mut conn = db.pool().acquire().await.unwrap();
            remains(&mut conn, *c.as_uuid(), &targets, None)
                .await
                .unwrap()
        }
    };
    assert!(
        alice_remains(&db).await,
        "requests are content left to delete"
    );
    // A key whose only content is a kind:9000 request still has some.
    let carol = Keys::generate();
    let carols = request(&db, c, channel, &carol, 9000, None).await;
    let mut conn = db.pool().acquire().await.unwrap();
    assert!(
        remains(
            &mut conn,
            *c.as_uuid(),
            &[carol.public_key().as_bytes().to_vec()],
            None
        )
        .await
        .unwrap(),
        "a lone kind:9000 request is content for profile cleanup's rerun"
    );
    drop(conn);
    for mode in [ExecutionMode::ReadOnly, ExecutionMode::Delete] {
        db.user_deletion_store()
            .run_message_batches(&options(c, &alice), mode, None, &mut Vec::new())
            .await
            .unwrap();
        if mode == ExecutionMode::ReadOnly {
            assert_eq!(rows_of(&db, c).await.len(), 7, "a preview changes nothing");
        }
    }
    let mut kept = vec![
        others_put.id.as_bytes().to_vec(),
        others_join.id.as_bytes().to_vec(),
        carols.id.as_bytes().to_vec(),
    ];
    kept.sort();
    assert_eq!(rows_of(&db, c).await, kept);
    for (event, live) in [
        (&join, false),
        (&leave, false),
        (&put, false),
        (&remove, false),
        (&decision, true),
        (&others_put, true),
        (&others_join, true),
        (&command, true),
    ] {
        let present: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE community_id = $1 AND id = $2 \
             AND deleted_at IS NULL AND kind = $3",
        )
        .bind(c.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(i32::from(event.kind.as_u16()))
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(present == 1, live, "kind {}", event.kind.as_u16());
    }
    assert!(
        !alice_remains(&db).await,
        "nothing is left for profile cleanup to find"
    );
}

/// A request stays identifiable as one until its event is erased, however its
/// row went: a request withdrawn before the erasure (its row gone, its event
/// soft-deleted and still holding its payload) and one whose row an earlier,
/// interrupted run removed (the row committed, the event still live) are both
/// erased on the next run, and their identity rows go with them. A kind:9000
/// command in an ordinary channel, which has no identity row, still stays.
/// Mutation: select requests by their `membership_authority_requests` row again
/// in `content_selected!` → both events outlive the account (RED); keep the
/// identity rows past the event → the last assertion goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_withdrawn_or_half_erased_request_is_still_erased() {
    let (db, c, channel, alice, bob) = setup().await;
    let withdrawn = request(&db, c, channel, &alice, 9000, None).await;
    let half_erased = request(&db, c, channel, &alice, 9001, None).await;
    let kept = request(&db, c, channel, &bob, 9000, None).await;
    let command = EventBuilder::new(Kind::Custom(9000), "")
        .tags([
            nostr::Tag::parse(["h", &channel.to_string()]).unwrap(),
            nostr::Tag::parse(["p", &bob.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(&alice)
        .unwrap();
    db.insert_event(Scope::Channel(c, channel), &command)
        .await
        .unwrap();
    // The withdrawal: the row is deleted, the event soft-deleted with its payload.
    for event in [&withdrawn, &half_erased] {
        sqlx::query(
            "DELETE FROM membership_authority_requests WHERE community_id = $1 AND request_id = $2",
        )
        .bind(c.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .unwrap();
    }
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(c.as_uuid())
        .bind(withdrawn.id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .unwrap();

    db.user_deletion_store()
        .run_message_batches(
            &options(c, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .unwrap();
    let present = |event: &nostr::Event| {
        let (db, id) = (db.clone(), event.id.as_bytes().to_vec());
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM events WHERE community_id = $1 AND id = $2 AND pubkey <> ''::bytea",
            )
            .bind(c.as_uuid())
            .bind(id)
            .fetch_one(db.pool())
            .await
            .unwrap()
        }
    };
    assert_eq!(
        present(&withdrawn).await,
        0,
        "a withdrawn request is erased"
    );
    assert_eq!(
        present(&half_erased).await,
        0,
        "a half-erased request is erased"
    );
    assert_eq!(present(&kept).await, 1, "another key's request stays");
    assert_eq!(present(&command).await, 1, "an ordinary command stays");
    let identities: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM membership_authority_request_events WHERE community_id = $1",
    )
    .bind(c.as_uuid())
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(identities, 1, "only the other key's request is still known");
}
