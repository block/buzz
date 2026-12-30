use super::private_state_postgres_tests::InterruptAfterCommit;
use super::scrub_postgres_tests::{options, setup};
use super::*;
use crate::scheduled_send::{
    ActiveSchedule, InstructionOutcome, PendingSchedule, ScheduleInstruction,
};
use crate::{user_deletion::ExecutionMode, CommunityId, Db};
use buzz_core::kind::{KIND_SCHEDULE_INSTRUCTION, KIND_SCHEDULE_STATUS};
use nostr::{EventBuilder, Keys, Kind, Tag};

const NOT_BEFORE: i64 = 1_900_000_000;

/// Store a pending schedule of `author`. With `relay`, end it as missed, which
/// stores a status signed by `relay` and keeps the instruction.
async fn schedule(db: &Db, community: CommunityId, author: &Keys, relay: Option<&Keys>) {
    let id = Uuid::new_v4().simple().to_string();
    let event = EventBuilder::new(Kind::Custom(KIND_SCHEDULE_INSTRUCTION as u16), "ciphertext")
        .tags([Tag::parse(["d", &id]).unwrap()])
        .sign_with_keys(author)
        .unwrap();
    let instruction = ScheduleInstruction {
        event: &event,
        schedule_id: &id,
        generation: 1,
        active: Some(ActiveSchedule {
            not_before: NOT_BEFORE,
            channel_id: Uuid::nil(),
            owner: None,
            owner_provenance: crate::scheduled_send::OwnerProvenance::None,
        }),
        nip_fi: None,
        disconnect_modes: &[crate::NipFiDisconnectMode::Enforce],
        max_pending: 100,
    };
    assert_eq!(
        db.store_schedule_instruction(community, &instruction, 0)
            .await
            .unwrap(),
        InstructionOutcome::Stored
    );
    let Some(relay) = relay else { return };
    let key = author.public_key().to_hex();
    let status = EventBuilder::new(Kind::Custom(KIND_SCHEDULE_STATUS as u16), "")
        .tags([
            Tag::parse(["d", &format!("{key}:{id}")]).unwrap(),
            Tag::parse(["p", &key]).unwrap(),
        ])
        .sign_with_keys(relay)
        .unwrap();
    let pending = PendingSchedule {
        author: &author.public_key().to_bytes(),
        schedule_id: &id,
        generation: 1,
    };
    assert!(db
        .end_schedule(community, &pending, None, &status, 100, NOT_BEFORE + 901)
        .await
        .unwrap());
}

/// The schedule rows, instruction and status events, and status mentions left in `community`.
async fn left(db: &Db, community: CommunityId) -> (i64, i64, i64, i64) {
    let rows = sqlx::query_scalar("SELECT count(*) FROM scheduled_sends WHERE community_id=$1")
        .bind(community.as_uuid())
        .fetch_one(db.pool())
        .await
        .unwrap();
    let mut events = [0, 0];
    for (count, kind) in events
        .iter_mut()
        .zip([KIND_SCHEDULE_INSTRUCTION, KIND_SCHEDULE_STATUS])
    {
        *count =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND kind=$2")
                .bind(community.as_uuid())
                .bind(kind as i32)
                .fetch_one(db.pool())
                .await
                .unwrap();
    }
    let mentions = sqlx::query_scalar("SELECT count(*) FROM event_mentions WHERE community_id=$1")
        .bind(community.as_uuid())
        .fetch_one(db.pool())
        .await
        .unwrap();
    (rows, events[0], events[1], mentions)
}

/// Deleting a user removes their schedules and those of their agents, with
/// the instructions and the statuses, and leaves another member's alone. A
/// run that stops after any batch leaves nothing behind once it is repeated.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn schedules_of_a_user_and_their_agents_are_removed_with_their_events() {
    let (db, c, _, alice, bob) = setup().await;
    let relay = Keys::generate();
    let agent = Keys::generate();
    db.ensure_user(crate::Scope::Home(c), agent.public_key().as_bytes())
        .await
        .unwrap();
    sqlx::query("UPDATE users SET agent_owner_pubkey=$2 WHERE community_id=$1 AND pubkey=$3")
        .bind(c.as_uuid())
        .bind(alice.public_key().as_bytes().as_slice())
        .bind(agent.public_key().as_bytes().as_slice())
        .execute(db.pool())
        .await
        .unwrap();
    for (author, ended) in [
        (&alice, false),
        (&alice, true),
        (&agent, false),
        (&agent, true),
        (&bob, false),
        (&bob, true),
    ] {
        schedule(&db, c, author, ended.then_some(&relay)).await;
    }
    assert_eq!(left(&db, c).await, (6, 6, 3, 3));

    let store = db.user_deletion_store();
    let opts = options(c, &alice);
    let preview = store
        .run_message_batches(&opts, ExecutionMode::ReadOnly, None, &mut Vec::new())
        .await
        .unwrap();
    // Four rows, four instructions, two statuses, and two status mentions, one item to a batch.
    assert_eq!((preview.items, preview.batches), (12, 12));
    assert_eq!(left(&db, c).await, (6, 6, 3, 3));

    let mut interrupted = 0;
    while store
        .run_message_batches(
            &opts,
            ExecutionMode::Delete,
            None,
            &mut InterruptAfterCommit(Vec::new()),
        )
        .await
        .is_err()
    {
        interrupted += 1;
        assert!(interrupted <= 12, "a repeated run must finish");
    }
    assert_eq!(interrupted, 12);
    assert_eq!(left(&db, c).await, (2, 2, 1, 1));
}
