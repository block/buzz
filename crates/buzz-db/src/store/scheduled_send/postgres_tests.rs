//! Schedule state transitions through the production entry points.

use super::*;
use crate::store::nip_fi_disconnect::{NipFiClaimOutcome, NipFiCommandClaim, NipFiDisconnectMode};

const ENFORCE_ONLY: &[NipFiDisconnectMode] = &[NipFiDisconnectMode::Enforce];

fn disconnect_claim<'a>(
    issuer: &'a str,
    jti: &'a str,
    target: [u8; 32],
    revoke_through: Option<i64>,
    until_secs: i64,
    until_nanos: i32,
    active_capacity: i64,
) -> NipFiCommandClaim<'a> {
    NipFiCommandClaim {
        issuer,
        jti,
        ttl_secs: 300,
        target_pubkey: target,
        revoke_through,
        until_secs,
        until_nanos,
        active_capacity,
        retained_capacity: 100,
        max_connection_lifetime_secs: 3600,
    }
}
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::postgres::PgPoolOptions;

const T: i64 = 1_900_000_000;

struct Fixture {
    db: Db,
    community: CommunityId,
    /// The quota the instructions are stored under.
    max_pending: i32,
}

async fn fixture() -> Fixture {
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .connect(&crate::test_support::database_url())
        .await
        .expect("test database");
    // Open the connections up front. A pool with one warm connection runs
    // racing writers one after another and the races below never happen.
    drop(futures_util::future::join_all((0..16).map(|_| pool.acquire())).await);
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("sched-{}.example", community.simple()))
        .execute(&pool)
        .await
        .expect("community");
    Fixture {
        db: Db::from_pool(pool),
        community: CommunityId::from_uuid(community),
        max_pending: 100,
    }
}

fn signed(keys: &Keys, kind: u32, created_at: i64, tags: &[[&str; 2]]) -> Event {
    EventBuilder::new(Kind::Custom(kind as u16), "ciphertext")
        .tags(
            tags.iter()
                .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
        )
        .custom_created_at(Timestamp::from(created_at as u64))
        .sign_with_keys(keys)
        .expect("signed event")
}

fn schedule_id() -> String {
    Uuid::new_v4().simple().to_string()
}

/// An instruction event for `generation`, created `generation` seconds in.
fn instruction_event(keys: &Keys, schedule: &str, generation: i64) -> Event {
    signed(
        keys,
        KIND_SCHEDULE_INSTRUCTION,
        1_800_000_000 + generation,
        &[["d", schedule], ["generation", &generation.to_string()]],
    )
}

fn status_event(relay: &Keys, author: &Keys, schedule: &str) -> Event {
    let author = author.public_key().to_hex();
    signed(
        relay,
        KIND_SCHEDULE_STATUS,
        T,
        &[["d", &format!("{author}:{schedule}")], ["p", &author]],
    )
}

const ACTIVE: ActiveSchedule = ActiveSchedule {
    not_before: T,
    channel_id: Uuid::from_u128(1),
    owner: None,
    owner_provenance: OwnerProvenance::None,
};

async fn new_community(db: &Db, prefix: &str) -> CommunityId {
    db.ensure_configured_community(
        crate::Scope::Fleet,
        &format!("{prefix}-{}.test", Uuid::new_v4().simple()),
    )
    .await
    .expect("community")
    .id
}

async fn head_state(db: &Db, community: CommunityId, author: &Keys, schedule: &str) -> String {
    db.schedule_head(community, &author.public_key().to_bytes(), schedule)
        .await
        .expect("head")
        .expect("schedule exists")
        .state
}

async fn store_gen1(
    db: &Db,
    community: CommunityId,
    signer: &Keys,
    schedule: &str,
    active: ActiveSchedule,
    nip_fi: Option<NipFiAdmissionContext<'_>>,
    now: i64,
) -> (Event, InstructionOutcome) {
    let ev = instruction_event(signer, schedule, 1);
    let outcome = db
        .store_schedule_instruction(
            community,
            &ScheduleInstruction {
                event: &ev,
                schedule_id: schedule,
                generation: 1,
                active: Some(active),
                nip_fi,
                disconnect_modes: ENFORCE_ONLY,
                max_pending: 100,
            },
            now,
        )
        .await
        .expect("store gen1");
    (ev, outcome)
}

fn fi_ctx<'a>(
    issuer: &'a str,
    iat: (i64, i32),
    adm: (i64, i32),
    owner: Option<[u8; 32]>,
) -> NipFiAdmissionContext<'a> {
    NipFiAdmissionContext {
        issuer,
        iat_secs: iat.0,
        iat_nanos: iat.1,
        admission: NipFiAdmissionTime::Exact(adm.0, adm.1),
        admission_owner: owner,
        grant_generation: None,
        authority_deadline: None,
    }
}

impl Fixture {
    async fn store(
        &self,
        event: &Event,
        schedule: &str,
        generation: i64,
        active: Option<ActiveSchedule>,
    ) -> InstructionOutcome {
        self.store_at(event, schedule, generation, active, T).await
    }

    /// [`Self::store`] with the relay's clock at `now`.
    async fn store_at(
        &self,
        event: &Event,
        schedule: &str,
        generation: i64,
        active: Option<ActiveSchedule>,
        now: i64,
    ) -> InstructionOutcome {
        let instruction = ScheduleInstruction {
            event,
            schedule_id: schedule,
            generation,
            active,
            nip_fi: None,
            disconnect_modes: ENFORCE_ONLY,
            max_pending: self.max_pending,
        };
        self.db
            .store_schedule_instruction(self.community, &instruction, now)
            .await
            .expect("store instruction")
    }

    /// Open a schedule at generation 1 and return its instruction.
    async fn open(&self, author: &Keys, schedule: &str, active: ActiveSchedule) -> Event {
        let event = instruction_event(author, schedule, 1);
        assert_eq!(
            self.store(&event, schedule, 1, Some(active)).await,
            InstructionOutcome::Stored
        );
        event
    }

    async fn state(&self, author: &Keys, schedule: &str) -> String {
        self.state_in(self.community, author, schedule).await
    }

    async fn state_in(&self, community: CommunityId, author: &Keys, schedule: &str) -> String {
        head_state(&self.db, community, author, schedule).await
    }

    async fn stored(&self, event: &Event) -> bool {
        self.db
            .get_event_by_id_including_deleted(
                crate::Scope::Community(self.community),
                event.id.as_bytes(),
            )
            .await
            .expect("read event")
            .is_some()
    }
}

/// The quota counts one author's pending schedules in one community. Racing
/// instructions cannot exceed it, a replacement does not count, and an ended
/// schedule frees its place.
/// Mutation: drop `lock_author_schedules` → RED (the race stores more than the
/// quota).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn racing_instructions_cannot_exceed_the_pending_quota() {
    let f = Fixture {
        max_pending: 3,
        ..fixture().await
    };
    let author = Keys::generate();
    let quota = ACTIVE;

    let attempts: Vec<_> = (0..12)
        .map(|_| {
            let schedule = schedule_id();
            (instruction_event(&author, &schedule, 1), schedule)
        })
        .collect();
    let outcomes = futures_util::future::join_all(
        attempts
            .iter()
            .map(|(event, schedule)| f.store(event, schedule, 1, Some(quota))),
    )
    .await;
    let stored: Vec<_> = attempts
        .iter()
        .zip(&outcomes)
        .filter(|(_, outcome)| **outcome == InstructionOutcome::Stored)
        .map(|((_, schedule), _)| schedule.clone())
        .collect();
    assert_eq!(stored.len(), 3, "{outcomes:?}");
    assert!(outcomes.iter().all(|outcome| matches!(
        outcome,
        InstructionOutcome::Stored | InstructionOutcome::QuotaExceeded
    )));

    // Another author and a replacement are outside the count.
    f.open(&Keys::generate(), &schedule_id(), quota).await;
    let replacement = instruction_event(&author, &stored[0], 2);
    assert_eq!(
        f.store(&replacement, &stored[0], 2, Some(quota)).await,
        InstructionOutcome::Stored
    );

    let cancel = instruction_event(&author, &stored[0], 3);
    assert_eq!(
        f.store(&cancel, &stored[0], 3, None).await,
        InstructionOutcome::Stored
    );
    let opened = schedule_id();
    f.open(&author, &opened, quota).await;
    let over = schedule_id();
    assert_eq!(
        f.store(&instruction_event(&author, &over, 1), &over, 1, Some(quota))
            .await,
        InstructionOutcome::QuotaExceeded
    );

    // The same number bounds the ended instructions kept for the author.
    // The one whose schedule ended earliest goes first, and its address
    // stays closed.
    let author_key = author.public_key().to_bytes();
    let miss = |schedule: String, now: i64| {
        let (f, author, author_key) = (&f, &author, &author_key);
        async move {
            let pending = PendingSchedule {
                author: author_key,
                schedule_id: &schedule,
                generation: 1,
            };
            let status = status_event(&Keys::generate(), author, &schedule);
            let ended =
                f.db.end_schedule(f.community, &pending, None, &status, f.max_pending, now)
                    .await
                    .unwrap();
            assert!(ended);
        }
    };
    let instruction_of = |schedule: &String| {
        let (event, _) = attempts.iter().find(|(_, id)| id == schedule).unwrap();
        event
    };
    miss(stored[1].clone(), T + 1).await;
    miss(stored[2].clone(), T + 2).await;
    assert!(f.stored(&cancel).await, "three ended instructions are kept");
    let last = instruction_event(&author, &opened, 2);
    assert_eq!(
        f.store_at(&last, &opened, 2, None, T + 3).await,
        InstructionOutcome::Stored
    );
    assert!(!f.stored(&cancel).await && f.stored(&last).await);
    assert_eq!(f.state(&author, &stored[0]).await, "author_cancelled");
    let another = schedule_id();
    f.open(&author, &another, quota).await;
    assert!(f.stored(instruction_of(&stored[1])).await);
    miss(another, T + 4).await;
    assert!(!f.stored(instruction_of(&stored[1])).await);
    assert!(f.stored(instruction_of(&stored[2])).await && f.stored(&last).await);
}

/// A release and a change to the same generation race: exactly one lands. An
/// accepted cancel or replacement means no message is stored, and a stored
/// message means the cancel or replacement was refused. Two releases store the
/// A relay cancellation covers a key's schedules and its agents', erases
/// their instructions, and leaves each schedule waiting for exactly one
/// status. A channel cancellation selects by channel id.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn relay_cancellation_erases_instructions_and_stores_one_status() {
    let f = fixture().await;
    let (owner, agent, bystander) = (Keys::generate(), Keys::generate(), Keys::generate());
    let owned = ActiveSchedule {
        owner: Some(owner.public_key().to_bytes()),
        ..ACTIVE
    };
    let elsewhere_channel = Uuid::from_u128(2);
    let elsewhere = ActiveSchedule {
        channel_id: elsewhere_channel,
        ..ACTIVE
    };
    let (own, agents, other, moved) = (schedule_id(), schedule_id(), schedule_id(), schedule_id());
    let own_event = f.open(&owner, &own, ACTIVE).await;
    let agent_event = f.open(&agent, &agents, owned).await;
    let other_event = f.open(&bystander, &other, ACTIVE).await;
    let moved_event = f.open(&bystander, &moved, elsewhere).await;

    let mut tx =
        f.db.begin_event_write_transaction(crate::WriteScope::Home(f.community))
            .await
            .unwrap();
    let cancelled = cancel_schedules_in_transaction(
        &mut tx,
        CancelTarget::Pubkey(&owner.public_key().to_bytes()),
        "banned",
        T,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(cancelled, 2);
    assert!(!f.stored(&own_event).await && !f.stored(&agent_event).await);
    assert_eq!(f.state(&owner, &own).await, "cancelled");
    assert_eq!(f.state(&agent, &agents).await, "cancelled");
    assert_eq!(f.state(&bystander, &other).await, "pending");

    let mut tx =
        f.db.begin_event_write_transaction(crate::WriteScope::Home(f.community))
            .await
            .unwrap();
    let cancelled = cancel_schedules_in_transaction(
        &mut tx,
        CancelTarget::Channel(elsewhere_channel),
        "channel_deleted",
        T,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(cancelled, 1);
    assert!(!f.stored(&moved_event).await && f.stored(&other_event).await);

    let waiting: Vec<_> =
        f.db.schedules_awaiting_status(T, i64::MAX)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.community_id == f.community)
            .map(|row| (row.schedule_id, row.reason))
            .collect();
    assert_eq!(waiting.len(), 3);
    assert!(waiting.contains(&(agents.clone(), "banned".to_string())));
    assert!(waiting.contains(&(moved.clone(), "channel_deleted".to_string())));

    let agent_key = agent.public_key().to_bytes();
    let status = signed(
        &Keys::generate(),
        KIND_SCHEDULE_STATUS,
        T + 5,
        &[
            ["d", &format!("{}:{agents}", agent.public_key().to_hex())],
            ["p", &agent.public_key().to_hex()],
        ],
    );
    for expected in [true, false] {
        assert_eq!(
            f.db.store_cancellation_status(f.community, &agent_key, &agents, &status)
                .await
                .unwrap(),
            expected
        );
    }
    assert!(f.stored(&status).await);
    // A cancelled schedule stays cancelled: its address is closed.
    let again = instruction_event(&agent, &agents, 2);
    assert_eq!(
        f.store(&again, &agents, 2, Some(owned)).await,
        InstructionOutcome::Ended
    );
    // The status was signed after the schedule ended, and is kept for the
    // status retention from then.
    f.db.expire_schedules(T, T + 4).await.unwrap();
    assert!(f.stored(&status).await);
    f.db.expire_schedules(T, T + 5).await.unwrap();
    assert!(!f.stored(&status).await);
}

/// A failed schedule keeps its instruction until the text retention passes
/// and its status until the status retention passes; then the address
/// reopens. Due schedules page in release order.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn retention_erases_the_text_then_the_status_and_reopens_the_address() {
    let f = fixture().await;
    let author = Keys::generate();
    let author_key = author.public_key().to_bytes();
    let (failed, later) = (schedule_id(), schedule_id());
    let instruction = f.open(&author, &failed, ACTIVE).await;
    f.open(
        &author,
        &later,
        ActiveSchedule {
            not_before: T + 10,
            ..ACTIVE
        },
    )
    .await;

    let due = |now: i64| {
        let f = &f;
        async move {
            let mut page = f.db.due_schedules(now, None, 1).await.unwrap();
            let mut all = Vec::new();
            while let Some(last) = page.pop() {
                page = f.db.due_schedules(now, Some(&last), 1).await.unwrap();
                all.push(last);
            }
            all.into_iter()
                .filter(|row| row.community_id == f.community)
                .map(|row| row.schedule_id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(due(T - 1).await, Vec::<String>::new());
    assert_eq!(due(T).await, vec![failed.clone()]);
    assert_eq!(due(T + 10).await, vec![failed.clone(), later.clone()]);

    let pending = PendingSchedule {
        author: &author_key,
        schedule_id: &failed,
        generation: 1,
    };
    let status = status_event(&Keys::generate(), &author, &failed);
    for expected in [true, false] {
        assert_eq!(
            f.db.end_schedule(
                f.community,
                &pending,
                Some("archived"),
                &status,
                f.max_pending,
                T,
            )
            .await
            .unwrap(),
            expected
        );
    }
    assert_eq!(due(T + 10).await, vec![later.clone()]);
    assert!(f.stored(&instruction).await && f.stored(&status).await);

    // Before either cutoff nothing changes.
    f.db.expire_schedules(T - 1, T - 1).await.unwrap();
    assert!(f.stored(&instruction).await);
    f.db.expire_schedules(T, T - 1).await.unwrap();
    assert!(!f.stored(&instruction).await && f.stored(&status).await);
    assert_eq!(f.state(&author, &failed).await, "failed");
    f.db.expire_schedules(T, T).await.unwrap();
    assert!(!f.stored(&status).await);
    assert_eq!(
        f.db.schedule_head(f.community, &author_key, &failed)
            .await
            .unwrap(),
        None
    );
    f.open(&author, &failed, ACTIVE).await;
    assert_eq!(f.state(&author, &later).await, "pending");
}

/// NIP-FI §Deferred actions: a disconnect command atomically writes its record
/// and cancels every pending send across all communities whose admission it
/// fences (author and owned agents, matching issuer, `iat <= C` covered while
/// `iat = C + 0.5s` is not), fences later acceptances and cancels from fenced
/// admissions, and enforces the per-issuer record capacity independently.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip_fi_disconnect_cancels_across_communities_respects_cutoff_and_fences_admissions() {
    let f = fixture().await;
    let c2 = new_community(&f.db, "sched-c2").await;

    let (owner, agent) = (Keys::generate(), Keys::generate());
    let owner_pk = owner.public_key().to_bytes();
    let iss_a = format!("https://issuer-a-{}.example", Uuid::new_v4().simple());
    let iss_b = format!("https://issuer-b-{}.example", Uuid::new_v4().simple());
    let cutoff: i64 = 1_800_000_000;
    let now = f.db.storage_clock_now().await.expect("storage clock");

    let store_fi = |community: CommunityId,
                    signer: &Keys,
                    schedule: &str,
                    issuer: &str,
                    iat: (i64, i32),
                    adm: (i64, i32),
                    recorded_owner: Option<[u8; 32]>| {
        let db = f.db.clone();
        let signer = signer.clone();
        let (schedule, issuer) = (schedule.to_string(), issuer.to_string());
        async move {
            let active = ActiveSchedule {
                owner: recorded_owner,
                ..ACTIVE
            };
            store_gen1(
                &db,
                community,
                &signer,
                &schedule,
                active,
                Some(fi_ctx(&issuer, iat, adm, recorded_owner)),
                T,
            )
            .await
            .1
        }
    };

    let (s_exact, s_half, s_agent_c2, s_other_iss) =
        (schedule_id(), schedule_id(), schedule_id(), schedule_id());
    for (c, signer, id, iss, iat, rec_owner) in [
        (f.community, &owner, &s_exact, &iss_a, (cutoff, 0), None),
        (
            f.community,
            &owner,
            &s_half,
            &iss_a,
            (cutoff, 500_000_000),
            None,
        ),
        (c2, &agent, &s_agent_c2, &iss_a, (cutoff, 0), Some(owner_pk)),
        (f.community, &owner, &s_other_iss, &iss_b, (cutoff, 0), None),
    ] {
        assert_eq!(
            store_fi(c, signer, id, iss, iat, now, rec_owner).await,
            InstructionOutcome::Stored
        );
    }

    // Record scoped disconnect on iss_a for `owner` with revoke_through = cutoff.
    // Disconnect writes only `nip_fi_disconnects` and does not touch `scheduled_sends`.
    let until_secs = now.0 + 60;
    assert_eq!(
        f.db.claim_nip_fi_disconnect(
            NipFiDisconnectMode::Enforce,
            &disconnect_claim(
                &iss_a,
                "jti-owner-cutoff",
                owner_pk,
                Some(cutoff),
                until_secs,
                0,
                1
            ),
        )
        .await
        .expect("record disconnect"),
        NipFiClaimOutcome::Claimed
    );
    assert_eq!(
        f.state(&owner, &s_exact).await,
        "pending",
        "disconnect itself must not touch tenant scheduled_sends tables"
    );

    // Background disconnect sweep cancels fenced sends across active communities
    // while respecting `revoke_through` and issuer isolation.
    let swept =
        f.db.cancel_disconnected_schedules(ENFORCE_ONLY, now.0, None, 100)
            .await
            .expect("cancel disconnected schedules");
    assert!(swept.cancelled >= 2);
    assert!(swept.drained);
    assert!(swept.max_recorded.is_some());
    // Re-sweeping with `after_recorded = swept.max_recorded` short-circuits cleanly.
    let idle =
        f.db.cancel_disconnected_schedules(ENFORCE_ONLY, now.0, swept.max_recorded, 100)
            .await
            .expect("idle disconnect sweep");
    assert_eq!(idle.cancelled, 0);
    assert!(idle.drained);
    assert_eq!(idle.max_recorded, swept.max_recorded);
    assert_eq!(f.state(&owner, &s_exact).await, "cancelled");
    assert_eq!(f.state_in(c2, &agent, &s_agent_c2).await, "cancelled");
    assert_eq!(f.state(&owner, &s_half).await, "pending");
    assert_eq!(f.state(&owner, &s_other_iss).await, "pending");

    // Check 12 fencing: fenced owner/agent rejected; unfenced iat or post-until admission accepted.
    assert_eq!(
        store_fi(
            f.community,
            &owner,
            &schedule_id(),
            &iss_a,
            (cutoff, 0),
            now,
            None
        )
        .await,
        InstructionOutcome::Disconnected
    );
    assert_eq!(
        store_fi(
            f.community,
            &agent,
            &schedule_id(),
            &iss_a,
            (cutoff, 0),
            now,
            Some(owner_pk)
        )
        .await,
        InstructionOutcome::Disconnected
    );
    assert_eq!(
        store_fi(
            f.community,
            &owner,
            &schedule_id(),
            &iss_a,
            (cutoff, 500_000_000),
            now,
            None,
        )
        .await,
        InstructionOutcome::Stored
    );
    assert_eq!(
        store_fi(
            f.community,
            &owner,
            &schedule_id(),
            &iss_a,
            (cutoff, 0),
            (until_secs + 10, 0),
            None,
        )
        .await,
        InstructionOutcome::Stored
    );
}

/// A fenced/quiescing community with more than one page of unpublished
/// cancellations MUST NOT starve an active community's status publication, and
/// retention MUST NOT delete a `cancelled` row whose status was never stored.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn fenced_community_does_not_starve_statuses_and_retention_keeps_unpublished_cancellations() {
    let f = fixture().await;
    let active = new_community(&f.db, "sched-act").await;
    let author = Keys::generate();
    let author_bytes = author.public_key().to_bytes();

    let seed_cancelled = |community: CommunityId, not_before: i64, channel_id: Uuid| {
        let db = f.db.clone();
        let author = author.clone();
        let sched = schedule_id();
        async move {
            let (_, outcome) = store_gen1(
                &db,
                community,
                &author,
                &sched,
                ActiveSchedule {
                    not_before,
                    channel_id,
                    owner: None,
                    owner_provenance: OwnerProvenance::None,
                },
                None,
                T - 6_000,
            )
            .await;
            assert_eq!(outcome, InstructionOutcome::Stored);
            assert_eq!(
                db.cancel_schedules(
                    community,
                    CancelTarget::Channel(channel_id),
                    "channel_deleted",
                    T
                )
                .await
                .unwrap(),
                1
            );
            sched
        }
    };

    // Seed 6 older unpublished cancellations in f.community (> LIMIT 5 below), then fence it.
    for i in 1..=6u128 {
        seed_cancelled(f.community, i as i64, Uuid::from_u128(i)).await;
    }
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(f.community.as_uuid())
        .execute(f.db.pool())
        .await
        .expect("fence community");

    // Seed one unpublished and one published cancellation in `active` (older than `T`).
    let active_sched = seed_cancelled(active, 10, Uuid::from_u128(8)).await;
    let published_sched = seed_cancelled(active, 20, Uuid::from_u128(9)).await;
    let published_status = status_event(&Keys::generate(), &author, &published_sched);
    assert!(f
        .db
        .store_cancellation_status(active, &author_bytes, &published_sched, &published_status)
        .await
        .expect("store cancellation status"));

    // A stored `kind:30361` status must be discoverable via `#p` (`event_mentions`
    // join), the exact query shape NIP-SL complete reads issue.
    let mut status_query = crate::EventQuery::for_community(active);
    status_query.kinds = Some(vec![KIND_SCHEDULE_STATUS as i32]);
    status_query.p_tag_hex = Some(author.public_key().to_hex());
    let found_statuses =
        f.db.query_events(crate::Scope::Community(active), &status_query)
            .await
            .expect("query status by #p");
    assert!(
        found_statuses
            .iter()
            .any(|se| se.event.id == published_status.id),
        "stored kind:30361 status must be indexed in event_mentions for #p queries"
    );

    // `schedules_awaiting_status(T, 5)` skips the 6 older fenced rows and returns `active_sched`.
    let awaiting =
        f.db.schedules_awaiting_status(T, 5)
            .await
            .expect("awaiting");
    assert!(
        awaiting.iter().all(|row| row.community_id != f.community),
        "fenced community must not appear in schedules_awaiting_status"
    );
    assert!(
        awaiting
            .iter()
            .any(|row| row.community_id == active && row.schedule_id == active_sched),
        "active community unpublished cancellation must not be starved by >LIMIT fenced rows"
    );
    // Claiming an unpublished cancellation holds it until `until` so other pods
    // skip signing a duplicate status.
    assert!(f
        .db
        .claim_cancellation_status(active, &author_bytes, &active_sched, T, T + 15)
        .await
        .expect("claim cancellation"));
    assert!(!f
        .db
        .claim_cancellation_status(active, &author_bytes, &active_sched, T + 5, T + 20)
        .await
        .expect("duplicate claim while held"));
    let held =
        f.db.schedules_awaiting_status(T + 5, 50)
            .await
            .expect("awaiting while held");
    assert!(
        held.iter()
            .all(|row| !(row.community_id == active && row.schedule_id == active_sched)),
        "held cancellation must be skipped until claim expires"
    );
    let after_lapse =
        f.db.schedules_awaiting_status(T + 15, 50)
            .await
            .expect("awaiting after lapse");
    assert!(
        after_lapse
            .iter()
            .any(|row| row.community_id == active && row.schedule_id == active_sched),
        "cancellation must reappear once its claim lapses"
    );

    // Retention expires the published cancellation while keeping the unpublished one.
    f.db.expire_schedules(T + 10_000_000, T + 10_000_000)
        .await
        .expect("expire");
    assert!(
        f.db.schedule_head(active, &author_bytes, &active_sched)
            .await
            .expect("head")
            .is_some(),
        "unpublished cancellation must survive retention until its status is stored"
    );
    assert!(
        f.db.schedule_head(active, &author_bytes, &published_sched)
            .await
            .expect("published head")
            .is_none(),
        "published cancellation past status_retention must be expired"
    );
    let remaining_mentions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM event_mentions WHERE community_id = $1 AND event_id = $2",
    )
    .bind(active.as_uuid())
    .bind(published_status.id.as_bytes().as_slice())
    .fetch_one(f.db.pool())
    .await
    .expect("count status mentions");
    assert_eq!(
        remaining_mentions, 0,
        "expired kind:30361 status must remove its event_mentions index row"
    );

    // Publish the surviving status (proves it remains publishable and leaves no
    // lingering `status_id IS NULL` row on shared-DB reruns).
    let active_status = status_event(&Keys::generate(), &author, &active_sched);
    assert!(f
        .db
        .store_cancellation_status(active, &author_bytes, &active_sched, &active_status)
        .await
        .expect("publish surviving cancellation"));
}

/// NIP-FI §Deferred actions: a write-fenced (`quiescing`/`fenced`) community
/// undergoing deletion MUST NOT block committing a disconnect record or
/// cancelling sends in active communities. If the fenced community later aborts
/// deletion back to `active`, `mark_schedule_sent_in_transaction` re-checks
/// `nip_fi_disconnects` against the stored `admitted_at` instant and returns
/// `Disconnected` for the fenced send, while a fresh reconnect admitted after
/// a past-`until` disconnect still sends normally.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip_fi_disconnect_commits_past_fenced_community_and_release_rechecks_fence() {
    let f = fixture().await;
    let fenced = new_community(&f.db, "sched-fenced").await;
    let tombstoned = new_community(&f.db, "sched-tomb").await;

    let author = Keys::generate();
    let author_bytes = author.public_key().to_bytes();
    let issuer = format!("https://issuer-fence-{}.example", Uuid::new_v4().simple());
    let now = f.db.storage_clock_now().await.expect("clock");

    let (s_active, s_fenced, s_tomb) = (schedule_id(), schedule_id(), schedule_id());
    let nip_fi = Some(fi_ctx(&issuer, (now.0 - 10, 0), now, None));
    for (community, sched) in [
        (f.community, &s_active),
        (fenced, &s_fenced),
        (tombstoned, &s_tomb),
    ] {
        let (_, outcome) = store_gen1(&f.db, community, &author, sched, ACTIVE, nip_fi, T).await;
        assert_eq!(outcome, InstructionOutcome::Stored);
    }

    // Fence `fenced` reversibly (`quiescing`) and permanently tombstone `tombstoned`.
    crate::test_support::set_deletion_state(f.db.pool(), *fenced.as_uuid(), "quiescing").await;
    crate::test_support::set_deletion_state(f.db.pool(), *tombstoned.as_uuid(), "tombstone").await;

    // Disconnect commits immediately into `nip_fi_disconnects` without touching
    // tenant communities (fenced or active). Then the single-leader disconnect
    // sweep cancels active communities and skips fenced/tombstoned ones.
    let outcome =
        f.db.claim_nip_fi_disconnect(
            NipFiDisconnectMode::Enforce,
            &disconnect_claim(&issuer, "jti-fenced", author_bytes, None, now.0 - 1, 0, 100),
        )
        .await
        .expect("disconnect must commit even when one community is write-fenced");
    assert_eq!(outcome, NipFiClaimOutcome::Claimed);

    f.db.cancel_disconnected_schedules(ENFORCE_ONLY, now.0, None, 100)
        .await
        .expect("sweep disconnected schedules");
    assert_eq!(
        f.state_in(f.community, &author, &s_active).await,
        "cancelled"
    );
    assert_eq!(f.state_in(fenced, &author, &s_fenced).await, "pending");

    // Sweep-gated retention: even once `retain_until_secs` has elapsed, the
    // pruner MUST retain the disconnect record while `s_fenced` is still
    // pending (because the fenced community could later abort back to active).
    sqlx::query("UPDATE nip_fi_disconnects SET retain_until_secs = $2 WHERE issuer = $1")
        .bind(&issuer)
        .bind(now.0 - 1)
        .execute(f.db.pool())
        .await
        .expect("age retain_until_secs");
    f.db.prune_expired_nip_fi_disconnects(100)
        .await
        .expect("sweep-gated prune");
    let still_kept: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nip_fi_disconnects WHERE issuer = $1 AND target_pubkey = $2",
    )
    .bind(&issuer)
    .bind(author_bytes.as_slice())
    .fetch_one(f.db.pool())
    .await
    .expect("count retained disconnect");
    assert_eq!(
        still_kept, 1,
        "pruner must keep expired disconnect row while a fenced pending send exists"
    );

    // Abort deletion back to `active`: `due_schedules` now sees `s_fenced` with
    // its stored NIP-FI `admitted_at`, and `mark_schedule_sent_in_transaction`
    // MUST refuse with `Disconnected` instead of sending it.
    crate::test_support::set_deletion_state(f.db.pool(), *fenced.as_uuid(), "active").await;
    let due_row =
        f.db.due_schedules(T, None, 1000)
            .await
            .expect("due")
            .into_iter()
            .find(|r| r.community_id == fenced && r.schedule_id == s_fenced)
            .expect("un-fenced schedule visible");
    let due_fi = DueNipFi {
        modes: ENFORCE_ONLY,
        issuer: due_row.issuer.as_deref().expect("issuer"),
        iat_secs: due_row.iat_secs.expect("iat_secs"),
        iat_nanos: due_row.iat_nanos.expect("iat_nanos"),
        admitted_at_secs: due_row.admitted_at_secs.expect("admitted_at_secs"),
        admitted_at_nanos: due_row.admitted_at_nanos.expect("admitted_at_nanos"),
        owner: None,
        grant_generation: None,
    };
    let mut tx =
        f.db.begin_event_write_transaction(crate::WriteScope::Home(fenced))
            .await
            .expect("begin tx");
    let pending = PendingSchedule {
        author: &author_bytes,
        schedule_id: &s_fenced,
        generation: 1,
    };
    let st = status_event(&Keys::generate(), &author, &s_fenced);
    assert_eq!(
        mark_schedule_sent_in_transaction(&mut tx, &pending, Some(due_fi), 300, || Ok((
            T,
            st.clone()
        )))
        .await
        .expect("mark sent recheck"),
        MarkSentOutcome::Disconnected,
        "fenced schedule must be refused as Disconnected after deletion abort"
    );
    drop(tx);

    // Kick-then-reconnect positive control: a fresh session admitted via
    // monotonic back-projection (`Monotonic(Instant::now() - 5ms)`) AFTER
    // `recorded_at` is NOT falsely fenced by the past-`until` disconnect
    // and sends cleanly.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let s_fresh = schedule_id();
    let fresh_fi = Some(NipFiAdmissionContext {
        issuer: &issuer,
        iat_secs: now.0 + 1,
        iat_nanos: 0,
        admission: NipFiAdmissionTime::Monotonic(
            std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(5))
                .unwrap_or_else(std::time::Instant::now),
        ),
        admission_owner: None,
        grant_generation: None,
        authority_deadline: None,
    });
    let (_, fresh_outcome) =
        store_gen1(&f.db, fenced, &author, &s_fresh, ACTIVE, fresh_fi, T).await;
    assert_eq!(
        fresh_outcome,
        InstructionOutcome::Stored,
        "fresh reconnect after past-until disconnect must not be blocked by drift margin"
    );

    // Aged-session kick-then-reconnect regression: a session admitted 1 s
    // after a past-`until` disconnect using a calibrated `StorageClockAnchor`
    // freezes its storage-clock `T0` at admission (<= 70 ms early). Even if
    // the session ages for hours/days before submitting a `kind:30360`, its
    // frozen `T0` stays past `recorded_at` and is NOT falsely fenced.
    let rec_clock = f.db.storage_clock_now().await.expect("clock after kick");
    let anchor_mono = std::time::Instant::now();
    let anchor = StorageClockAnchor {
        storage_time: rec_clock,
        mono_after: anchor_mono,
    };
    let frozen_reconnect = anchor
        .project_admission_time(anchor_mono + std::time::Duration::from_secs(1))
        .expect("fresh anchor projects reconnect");
    let s_aged = schedule_id();
    let aged_fi = Some(NipFiAdmissionContext {
        issuer: &issuer,
        iat_secs: now.0 + 1,
        iat_nanos: 0,
        admission: NipFiAdmissionTime::Exact(frozen_reconnect.0, frozen_reconnect.1),
        admission_owner: None,
        grant_generation: None,
        authority_deadline: None,
    });
    let (_, aged_outcome) = store_gen1(&f.db, fenced, &author, &s_aged, ACTIVE, aged_fi, T).await;
    assert_eq!(
        aged_outcome,
        InstructionOutcome::Stored,
        "calibrated post-kick session must not drift back across recorded_at as it ages"
    );

    // Generation-scoped disconnect cancel: if the author replaces `s_fenced`
    // with generation 2 on a fresh post-disconnect session before the release
    // worker executes its follow-up cancel for generation 1, `CancelTarget::Schedule`
    // MUST NOT cancel generation 2.
    let gen2_event = signed(
        &author,
        KIND_SCHEDULE_INSTRUCTION,
        T - 90,
        &[["d", &s_fenced], ["generation", "2"]],
    );
    let gen2_ins = ScheduleInstruction {
        event: &gen2_event,
        schedule_id: &s_fenced,
        generation: 2,
        active: Some(ACTIVE),
        nip_fi: fresh_fi,
        disconnect_modes: ENFORCE_ONLY,
        max_pending: 100,
    };
    // A fresh valid login MUST NOT replace a fenced-but-unswept pending send:
    // `store_schedule_instruction` cancels it durably as `disconnected` and
    // refuses the replacement as `Ended`.
    assert_eq!(
        f.db.store_schedule_instruction(fenced, &gen2_ins, T)
            .await
            .expect("refuse replacing fenced send"),
        InstructionOutcome::Ended
    );
    assert_eq!(f.state_in(fenced, &author, &s_fenced).await, "cancelled");

    // Once no fenced pending send remains, the sweep-gated pruner deletes the
    // expired disconnect row.
    assert!(
        f.db.prune_expired_nip_fi_disconnects(100)
            .await
            .expect("prune after cancel")
            >= 1
    );
    let after_prune: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nip_fi_disconnects WHERE issuer = $1 AND target_pubkey = $2",
    )
    .bind(&issuer)
    .bind(author_bytes.as_slice())
    .fetch_one(f.db.pool())
    .await
    .expect("count after prune");
    assert_eq!(
        after_prune, 0,
        "pruner deletes row once no fenced send remains"
    );

    // On an unfenced send, advancing to generation 2 protects it from a stale
    // generation-1 `CancelTarget::Schedule` cancel.
    let s_fresh = schedule_id();
    let (_, stored) = store_gen1(&f.db, fenced, &author, &s_fresh, ACTIVE, fresh_fi, T).await;
    assert_eq!(stored, InstructionOutcome::Stored);
    let fresh_gen2_event = signed(
        &author,
        KIND_SCHEDULE_INSTRUCTION,
        T - 80,
        &[["d", &s_fresh], ["generation", "2"]],
    );
    let fresh_gen2_ins = ScheduleInstruction {
        event: &fresh_gen2_event,
        schedule_id: &s_fresh,
        generation: 2,
        active: Some(ACTIVE),
        nip_fi: fresh_fi,
        disconnect_modes: ENFORCE_ONLY,
        max_pending: 100,
    };
    assert_eq!(
        f.db.store_schedule_instruction(fenced, &fresh_gen2_ins, T)
            .await
            .expect("store fresh gen 2"),
        InstructionOutcome::Stored
    );
    let cancelled_stale =
        f.db.cancel_schedules(
            fenced,
            CancelTarget::Schedule {
                author: &author_bytes,
                schedule_id: &s_fresh,
                generation: 1,
            },
            "disconnected",
            T,
        )
        .await
        .expect("cancel stale gen 1");
    assert_eq!(
        cancelled_stale, 0,
        "stale generation-1 cancel must not cancel generation 2"
    );
    assert_eq!(f.state_in(fenced, &author, &s_fresh).await, "pending");
}

/// Concurrent accept-vs-disconnect without cross-feature locking:
/// 1. Races concurrent `store_schedule_instruction` and `record_nip_fi_disconnect`
///    for the same `(issuer, author)` and asserts that whether accept returned
///    `Disconnected` or `Stored`, `mark_schedule_sent_in_transaction` refuses
///    release with `Disconnected` and `cancel_disconnected_schedules` cancels
///    every stored racing row.
/// 2. Verifies monotonic back-projection stays fail-closed early when an accept
///    experiences pool/lock delay before reaching `storage_clock_now_on`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_accept_and_disconnect_never_release_fenced_send() {
    let f = fixture().await;

    for i in 0..8 {
        let racer = Keys::generate();
        let racer_bytes = racer.public_key().to_bytes();
        let race_issuer = format!("https://issuer-race-{}.example", Uuid::new_v4().simple());
        let sched = schedule_id();
        let t0 = f.db.storage_clock_now().await.expect("race clock");
        let nip_fi = Some(fi_ctx(&race_issuer, (t0.0 - 10, 0), t0, None));
        let race_jti = format!("jti-race-{i}");
        let race_claim =
            disconnect_claim(&race_issuer, &race_jti, racer_bytes, None, t0.0 - 1, 0, 100);
        let ((_, accept_outcome), disc_res) = tokio::join!(
            store_gen1(&f.db, f.community, &racer, &sched, ACTIVE, nip_fi, T),
            f.db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &race_claim)
        );
        assert_eq!(
            disc_res.expect("race disconnect"),
            NipFiClaimOutcome::Claimed
        );
        match accept_outcome {
            InstructionOutcome::Stored => {
                // Release-time check MUST refuse with `Disconnected` even before
                // the background sweep runs.
                let mut tx =
                    f.db.begin_event_write_transaction(crate::WriteScope::Home(f.community))
                        .await
                        .expect("begin tx");
                let pending = PendingSchedule {
                    author: &racer_bytes,
                    schedule_id: &sched,
                    generation: 1,
                };
                let due_fi = DueNipFi {
                    modes: ENFORCE_ONLY,
                    issuer: &race_issuer,
                    iat_secs: t0.0 - 10,
                    iat_nanos: 0,
                    admitted_at_secs: t0.0,
                    admitted_at_nanos: t0.1,
                    owner: None,
                    grant_generation: None,
                };
                let st = status_event(&Keys::generate(), &racer, &sched);
                assert_eq!(
                    mark_schedule_sent_in_transaction(&mut tx, &pending, Some(due_fi), 300, || Ok(
                        (T, st.clone())
                    ))
                    .await
                    .expect("mark sent"),
                    MarkSentOutcome::Disconnected,
                    "racing stored send must never release after disconnect"
                );
                drop(tx);

                // Background sweep cancels it cleanly.
                f.db.cancel_disconnected_schedules(ENFORCE_ONLY, t0.0, None, 100)
                    .await
                    .expect("sweep racing send");
                assert_eq!(f.state(&racer, &sched).await, "cancelled");
            }
            InstructionOutcome::Disconnected => {
                assert!(f
                    .db
                    .schedule_head(f.community, &racer_bytes, &sched)
                    .await
                    .expect("head")
                    .is_none());
            }
            other => panic!("unexpected race accept outcome: {other:?}"),
        }
    }

    // Monotonic back-projection after delay: a session admitted BEFORE a
    // past-`until` disconnect whose accept is delayed >100 ms still reconstructs
    // `T0 <= recorded_at` and is rejected as `Disconnected`.
    {
        let delayed_author = Keys::generate();
        let delayed_bytes = delayed_author.public_key().to_bytes();
        let delayed_issuer = format!("https://issuer-wait-{}.example", Uuid::new_v4().simple());
        let admitted_mono = std::time::Instant::now();
        let now_before = f.db.storage_clock_now().await.expect("clock");

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert_eq!(
            f.db.claim_nip_fi_disconnect(
                NipFiDisconnectMode::Enforce,
                &disconnect_claim(
                    &delayed_issuer,
                    "jti-delayed",
                    delayed_bytes,
                    None,
                    now_before.0 - 1,
                    0,
                    100
                ),
            )
            .await
            .expect("record disconnect"),
            NipFiClaimOutcome::Claimed
        );
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;

        let sched = schedule_id();
        let fi = Some(NipFiAdmissionContext {
            issuer: &delayed_issuer,
            iat_secs: now_before.0 - 10,
            iat_nanos: 0,
            admission: NipFiAdmissionTime::Monotonic(admitted_mono),
            admission_owner: None,
            grant_generation: None,
            authority_deadline: None,
        });
        let (_, delayed_outcome) =
            store_gen1(&f.db, f.community, &delayed_author, &sched, ACTIVE, fi, T).await;
        assert_eq!(
            delayed_outcome,
            InstructionOutcome::Disconnected,
            "delayed monotonic accept admitted before disconnect must still be fenced"
        );
    }

    // Release-vs-disconnect serialization: while an in-flight release tx holds
    // the shared `(issuer, target)` advisory lock after passing the fence check,
    // `record_nip_fi_disconnect` MUST block until that release tx finishes so
    // a release can never commit after `POST /api/nip-fi/disconnect` answers 200.
    {
        let ser_author = Keys::generate();
        let ser_bytes = ser_author.public_key().to_bytes();
        let ser_issuer = format!("https://issuer-ser-{}.example", Uuid::new_v4().simple());
        let t_adm = f.db.storage_clock_now().await.expect("clock");
        let sched = schedule_id();
        let fi = Some(NipFiAdmissionContext {
            issuer: &ser_issuer,
            iat_secs: t_adm.0 - 10,
            iat_nanos: 0,
            admission: NipFiAdmissionTime::Exact(t_adm.0, t_adm.1),
            admission_owner: None,
            grant_generation: None,
            authority_deadline: None,
        });
        let (instr_event, outcome) =
            store_gen1(&f.db, f.community, &ser_author, &sched, ACTIVE, fi, T).await;
        assert_eq!(outcome, InstructionOutcome::Stored);

        // Window enforcement in SQL: `now > not_before + release_window` refuses release.
        let pending = PendingSchedule {
            author: &ser_bytes,
            schedule_id: &sched,
            generation: 1,
        };
        let due_fi = DueNipFi {
            modes: ENFORCE_ONLY,
            issuer: &ser_issuer,
            iat_secs: t_adm.0 - 10,
            iat_nanos: 0,
            admitted_at_secs: t_adm.0,
            admitted_at_nanos: t_adm.1,
            owner: None,
            grant_generation: None,
        };
        let st_late = status_event(&Keys::generate(), &ser_author, &sched);
        let mut late_tx =
            f.db.begin_event_write_transaction(crate::WriteScope::Home(f.community))
                .await
                .expect("late tx");
        assert_eq!(
            mark_schedule_sent_in_transaction(&mut late_tx, &pending, Some(due_fi), 300, || Ok((
                T + 301,
                st_late.clone()
            )))
            .await
            .expect("late mark sent"),
            MarkSentOutcome::WindowExpired,
            "release past not_before + release_window must not commit as sent"
        );
        drop(late_tx);

        // Hold an open release tx past `mark_schedule_sent_in_transaction`.
        let st = status_event(&Keys::generate(), &ser_author, &sched);
        let mut release_tx =
            f.db.begin_event_write_transaction(crate::WriteScope::Home(f.community))
                .await
                .expect("release tx");
        assert!(matches!(
            mark_schedule_sent_in_transaction(&mut release_tx, &pending, Some(due_fi), 300, || {
                Ok((T, st.clone()))
            })
            .await
            .expect("mark sent"),
            MarkSentOutcome::Sent(_)
        ));

        let db_for_disc = f.db.clone();
        let iss_for_disc = ser_issuer.clone();
        let disc_handle = tokio::spawn(async move {
            db_for_disc
                .claim_nip_fi_disconnect(
                    NipFiDisconnectMode::Enforce,
                    &disconnect_claim(
                        &iss_for_disc,
                        "jti-ser",
                        ser_bytes,
                        None,
                        t_adm.0 + 60,
                        0,
                        100,
                    ),
                )
                .await
        });

        // Disconnect must stay blocked while `release_tx` is uncommitted.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(
            !disc_handle.is_finished(),
            "claim_nip_fi_disconnect must serialize behind an in-flight release tx"
        );

        // Committing the release unblocks `claim_nip_fi_disconnect`.
        release_tx.commit().await.expect("commit release");
        assert_eq!(
            disc_handle.await.expect("join").expect("disconnect"),
            NipFiClaimOutcome::Claimed
        );

        // After `sent` erases the instruction (`instruction_stored = false`),
        // resending the same instruction returns `Ended` (check 5), not `Duplicate`.
        let head =
            f.db.schedule_head(f.community, &ser_bytes, &sched)
                .await
                .expect("head")
                .expect("head present");
        assert!(!head.instruction_stored);
        assert_eq!(
            InstructionOutcome::decided_by_head(Some(&head), &instr_event, 1, true),
            Some(InstructionOutcome::Ended),
            "erased instruction must not report Duplicate after send ended"
        );
    }
}

/// A status event carries a mention of its schedule's author. Expiring the
/// status deletes its `event_mentions` row and queues a cleanup item that
/// names the author, in that transaction; the author's index row stays until
/// the worker applies the item.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn expiring_a_status_queues_cleanup_of_the_authors_index_row() {
    let f = fixture().await;
    crate::user_mentions::activate(f.db.pool()).await.unwrap();
    let author = Keys::generate();
    let id = schedule_id();
    f.open(&author, &id, ACTIVE).await;
    let mut tx =
        f.db.begin_event_write_transaction(crate::WriteScope::Home(f.community))
            .await
            .unwrap();
    cancel_schedules_in_transaction(
        &mut tx,
        CancelTarget::Pubkey(&author.public_key().to_bytes()),
        "banned",
        T,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let status = signed(
        &Keys::generate(),
        KIND_SCHEDULE_STATUS,
        T + 5,
        &[
            ["d", &format!("{}:{id}", author.public_key().to_hex())],
            ["p", &author.public_key().to_hex()],
        ],
    );
    assert!(f
        .db
        .store_cancellation_status(f.community, &author.public_key().to_bytes(), &id, &status)
        .await
        .unwrap());

    let home = crate::Scope::Home(f.community);
    let claim = || async {
        f.db.outbox_store()
            .claim_due(
                &home,
                &[crate::user_mentions::OUTBOX_KIND],
                100,
                std::time::Duration::from_secs(300),
            )
            .await
            .unwrap()
            .items
    };
    let indexer = f.db.user_mention_indexer();
    for item in claim().await {
        indexer.apply(&item).await.unwrap();
    }
    let rows = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM user_mentions WHERE community_id = $1 AND pubkey_hex = $2",
        )
        .bind(f.community.as_uuid())
        .bind(author.public_key().to_hex())
        .fetch_one(f.db.pool())
        .await
        .unwrap()
    };
    assert_eq!(rows().await, 1, "the status is indexed");

    f.db.expire_schedules(T, T + 5).await.unwrap();
    assert!(!f.stored(&status).await);
    assert_eq!(
        rows().await,
        1,
        "the expiring transaction deletes no index row"
    );
    let cleanup = claim().await;
    assert_eq!(cleanup.len(), 1, "one cleanup item for the removed status");
    assert_eq!(
        cleanup[0].payload["recipients"],
        serde_json::json!([author.public_key().to_hex()])
    );
    assert_eq!(cleanup[0].channel_id, None, "status events have no channel");
    indexer.apply(&cleanup[0]).await.unwrap();
    assert_eq!(rows().await, 0);
}

/// A community with its allowlist switched on, its owner, and its issuer.
async fn allowlisted_community(db: &Db) -> (CommunityId, Keys, String) {
    let owner = Keys::generate();
    let host = format!("sched-grant-{}.example.org", Uuid::new_v4().simple());
    let crate::CreateCommunityWithOwnerResult::Created(community) = db
        .create_community_with_owner(
            crate::Scope::Fleet,
            &host,
            &owner.public_key().to_hex(),
            &Keys::generate(),
        )
        .await
        .expect("community")
        .outcome
    else {
        panic!("new community");
    };
    db.set_nip_fi_allowlist_enabled(crate::Scope::Home(community.id), &host, true)
        .await
        .expect("enable")
        .expect("switch");
    (
        community.id,
        owner,
        format!("urn:buzz:nip-fi:allowlist:https://{host}"),
    )
}

/// Add or remove `key` on `community`'s list as its `owner`. Returns the
/// key's generation after the edit (`None` once removed).
async fn edit_grant(
    db: &Db,
    (community, owner, _): &(CommunityId, Keys, String),
    key: &[u8; 32],
    add: bool,
) -> Option<i64> {
    let mut id = [0u8; 32];
    id[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    let outcome = db
        .mutate_nip_fi_allowlist(
            crate::Scope::Home(*community),
            &owner.public_key().to_bytes(),
            key,
            &id,
            chrono::Utc::now().timestamp() as u64,
            add,
        )
        .await
        .expect("mutate");
    assert!(
        matches!(
            outcome.1,
            crate::store::nip_fi_virtual::NipFiAllowlistMutation::Applied { .. }
        ),
        "list edit refused"
    );
    db.nip_fi_virtual_grant(crate::Scope::Home(*community), key)
        .await
        .expect("grant read")
}

/// Release `schedule` in a transaction that is rolled back, reporting only
/// whether the virtual grant check would let it send.
#[allow(clippy::too_many_arguments)]
async fn release_outcome(
    db: &Db,
    community: CommunityId,
    issuer: &str,
    author: &Keys,
    owner: Option<[u8; 32]>,
    schedule: &str,
    adm: (i64, i32),
    grant_generation: i64,
) -> MarkSentOutcome {
    let author_bytes = author.public_key().to_bytes();
    let mut tx = db
        .begin_event_write_transaction(crate::WriteScope::Home(community))
        .await
        .expect("release tx");
    let status = status_event(&Keys::generate(), author, schedule);
    let outcome = mark_schedule_sent_in_transaction(
        &mut tx,
        &PendingSchedule {
            author: &author_bytes,
            schedule_id: schedule,
            generation: 1,
        },
        Some(DueNipFi {
            modes: ENFORCE_ONLY,
            issuer,
            iat_secs: adm.0 - 3600,
            iat_nanos: 0,
            admitted_at_secs: adm.0,
            admitted_at_nanos: adm.1,
            owner,
            grant_generation: Some(grant_generation),
        }),
        300,
        || Ok((T, status.clone())),
    )
    .await
    .expect("mark sent");
    drop(tx);
    outcome
}

/// A queued send admitted under a virtual grant keeps the generation it was
/// accepted under. Removing the principal fences it at release and at accept, a
/// regrant admits new work but never revives it, and the sweep cancels only
/// the retired generation. The same owner's grant in another community, and
/// a self client in the same one, are untouched.
/// Mutations: `is_grant_withdrawn` returning false → RED (the removed
/// agent's send releases); dropping the generation from the sweep's
/// `NOT EXISTS` → RED (a regranted principal's stale send survives the sweep).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn removed_virtual_grant_fences_queued_sends_and_regrant_revives_nothing() {
    let f = fixture().await;
    let a = allowlisted_community(&f.db).await;
    let b = allowlisted_community(&f.db).await;
    let (block, agent, client) = (Keys::generate(), Keys::generate(), Keys::generate());
    let block_key = block.public_key().to_bytes();
    let g1 = edit_grant(&f.db, &a, &block_key, true)
        .await
        .expect("granted");
    let c1 = edit_grant(&f.db, &a, &client.public_key().to_bytes(), true)
        .await
        .expect("granted");
    let gb = edit_grant(&f.db, &b, &block_key, true)
        .await
        .expect("granted");

    // Issue time predates admission by an hour. This context carries no expiry.
    let adm = f.db.storage_clock_now().await.expect("clock");
    let ctx = |issuer, owner, generation| NipFiAdmissionContext {
        grant_generation: Some(generation),
        ..fi_ctx(issuer, (adm.0 - 3600, 0), adm, owner)
    };
    let delegated = ActiveSchedule {
        owner: Some(block_key),
        owner_provenance: OwnerProvenance::NipFi,
        ..ACTIVE
    };
    let accept = |community, author: &Keys, schedule: &str, active, nip_fi| {
        let (db, author, schedule) = (f.db.clone(), author.clone(), schedule.to_owned());
        async move {
            store_gen1(&db, community, &author, &schedule, active, Some(nip_fi), T)
                .await
                .1
        }
    };
    let (s_agent, s_client, s_other) = (schedule_id(), schedule_id(), schedule_id());
    let owned = Some(block_key);
    assert_eq!(
        accept(a.0, &agent, &s_agent, delegated, ctx(&a.2, owned, g1)).await,
        InstructionOutcome::Stored
    );
    assert_eq!(
        accept(a.0, &client, &s_client, ACTIVE, ctx(&a.2, None, c1)).await,
        InstructionOutcome::Stored
    );
    assert_eq!(
        accept(b.0, &agent, &s_other, delegated, ctx(&b.2, owned, gb)).await,
        InstructionOutcome::Stored
    );
    // The original grant still permits release.
    assert!(matches!(
        release_outcome(&f.db, a.0, &a.2, &agent, owned, &s_agent, adm, g1).await,
        MarkSentOutcome::Sent(_)
    ));

    // Remove Block in A, then regrant it.
    assert_eq!(edit_grant(&f.db, &a, &block_key, false).await, None);
    let g2 = edit_grant(&f.db, &a, &block_key, true)
        .await
        .expect("regranted");
    assert_ne!(g2, g1);

    assert_eq!(
        release_outcome(&f.db, a.0, &a.2, &agent, owned, &s_agent, adm, g1).await,
        MarkSentOutcome::Disconnected,
        "a regrant must not revive work queued under the removed generation"
    );
    assert_eq!(
        accept(a.0, &agent, &schedule_id(), delegated, ctx(&a.2, owned, g1)).await,
        InstructionOutcome::Disconnected,
        "an old session cannot enqueue after removal"
    );
    let s_fresh = schedule_id();
    assert_eq!(
        accept(a.0, &agent, &s_fresh, delegated, ctx(&a.2, owned, g2)).await,
        InstructionOutcome::Stored,
        "a session admitted after the regrant enqueues"
    );

    let (cancelled, drained) =
        f.db.cancel_ungranted_schedules(T, 100)
            .await
            .expect("sweep");
    assert_eq!((cancelled, drained), (1, true));
    assert_eq!(f.state_in(a.0, &agent, &s_agent).await, "cancelled");
    assert_eq!(f.state_in(a.0, &agent, &s_fresh).await, "pending");
    assert_eq!(f.state_in(a.0, &client, &s_client).await, "pending");
    assert_eq!(f.state_in(b.0, &agent, &s_other).await, "pending");
    assert!(matches!(
        release_outcome(&f.db, b.0, &b.2, &agent, owned, &s_other, adm, gb).await,
        MarkSentOutcome::Sent(_)
    ));
    assert!(matches!(
        release_outcome(&f.db, a.0, &a.2, &client, None, &s_client, adm, c1).await,
        MarkSentOutcome::Sent(_)
    ));
}

/// `write_instruction` rechecks `authority_deadline` against the post-lock
/// storage clock (`now >= deadline` refuses as `Disconnected`), while an
/// already-accepted send remains eligible to execute after its deadline.
/// Mutation: removing `is_authority_expired` from `write_instruction` stores
/// the expired-deadline instruction → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn write_instruction_rejects_expired_authority_deadline_while_release_still_executes() {
    let f = fixture().await;
    let a = allowlisted_community(&f.db).await;
    let client = Keys::generate();
    let g1 = edit_grant(&f.db, &a, &client.public_key().to_bytes(), true)
        .await
        .expect("granted");
    let now = f.db.storage_clock_now().await.expect("storage clock");

    let mk_fi = |deadline| NipFiAdmissionContext {
        grant_generation: Some(g1),
        authority_deadline: Some(deadline),
        ..fi_ctx(&a.2, (now.0 - 10, 0), now, None)
    };

    // Future deadline accepts.
    let s_ok = schedule_id();
    let (_, outcome) = store_gen1(
        &f.db,
        a.0,
        &client,
        &s_ok,
        ACTIVE,
        Some(mk_fi((now.0 + 300, 0))),
        T,
    )
    .await;
    assert_eq!(outcome, InstructionOutcome::Stored);

    // At or past storage clock refuses as Disconnected.
    for expired in [(now.0, 0), (now.0 - 1, 0)] {
        let s_bad = schedule_id();
        let (_, outcome) =
            store_gen1(&f.db, a.0, &client, &s_bad, ACTIVE, Some(mk_fi(expired)), T).await;
        assert_eq!(
            outcome,
            InstructionOutcome::Disconnected,
            "expired authority_deadline {expired:?} must refuse"
        );
    }

    // Already-accepted schedule still releases (independent of assertion expiry).
    assert!(matches!(
        release_outcome(&f.db, a.0, &a.2, &client, None, &s_ok, now, g1).await,
        MarkSentOutcome::Sent(_)
    ));
}

/// The channel a schedule row is keyed to, read straight from the table.
async fn row_channel(
    f: &Fixture,
    community: CommunityId,
    author: &Keys,
    schedule: &str,
) -> Option<Uuid> {
    sqlx::query_scalar(
        "SELECT channel_id FROM scheduled_sends \
         WHERE community_id = $1 AND author = $2 AND schedule_id = $3",
    )
    .bind(community.as_uuid())
    .bind(author.public_key().to_bytes().as_slice())
    .bind(schedule)
    .fetch_one(f.db.pool())
    .await
    .expect("schedule row")
}

async fn cancel_in_tx(f: &Fixture, target: CancelTarget<'_>) -> u64 {
    let mut tx =
        f.db.begin_event_write_transaction(crate::WriteScope::Home(f.community))
            .await
            .unwrap();
    let n = cancel_schedules_in_transaction(&mut tx, target, "banned", T)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    n
}

/// Ending a schedule keeps its channel key. Every end path (author cancel,
/// failed, missed, sent, relay cancel by key, by channel and by address, and
/// the disconnect sweep) leaves `channel_id` on the row, and a channel
/// cancellation still selects only pending rows.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn ending_a_schedule_keeps_its_channel_key() {
    let f = fixture().await;
    let author = Keys::generate();
    let author_key = author.public_key().to_bytes();
    let channel = ACTIVE.channel_id;
    let relay = Keys::generate();

    // Author cancel: a generation-2 instruction without an active body.
    let s_author = schedule_id();
    f.open(&author, &s_author, ACTIVE).await;
    let cancel = instruction_event(&author, &s_author, 2);
    assert_eq!(
        f.store(&cancel, &s_author, 2, None).await,
        InstructionOutcome::Stored
    );
    assert_eq!(f.state(&author, &s_author).await, "author_cancelled");

    // Failed and missed through `end_schedule`.
    let (s_failed, s_missed) = (schedule_id(), schedule_id());
    for (schedule, reason) in [(&s_failed, Some("archived")), (&s_missed, None)] {
        f.open(&author, schedule, ACTIVE).await;
        let pending = PendingSchedule {
            author: &author_key,
            schedule_id: schedule,
            generation: 1,
        };
        let status = status_event(&relay, &author, schedule);
        assert!(f
            .db
            .end_schedule(f.community, &pending, reason, &status, f.max_pending, T)
            .await
            .unwrap());
    }
    assert_eq!(f.state(&author, &s_failed).await, "failed");
    assert_eq!(f.state(&author, &s_missed).await, "missed");

    // Sent.
    let s_sent = schedule_id();
    f.open(&author, &s_sent, ACTIVE).await;
    let pending = PendingSchedule {
        author: &author_key,
        schedule_id: &s_sent,
        generation: 1,
    };
    let status = status_event(&relay, &author, &s_sent);
    let mut tx =
        f.db.begin_event_write_transaction(crate::WriteScope::Home(f.community))
            .await
            .unwrap();
    let sent =
        mark_schedule_sent_in_transaction(&mut tx, &pending, None, 300, || Ok((T, status.clone())))
            .await
            .unwrap();
    assert!(matches!(sent, MarkSentOutcome::Sent(_)));
    tx.commit().await.unwrap();
    assert_eq!(f.state(&author, &s_sent).await, "sent");

    // Relay cancellation by key, by address and by channel.
    let (s_key, s_addr, s_chan, s_still) =
        (schedule_id(), schedule_id(), schedule_id(), schedule_id());
    let other_channel = Uuid::from_u128(7);
    let (by_key, by_addr, by_chan, still) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let elsewhere = ActiveSchedule {
        channel_id: other_channel,
        ..ACTIVE
    };
    f.open(&by_key, &s_key, ACTIVE).await;
    f.open(&by_addr, &s_addr, ACTIVE).await;
    f.open(&by_chan, &s_chan, elsewhere).await;
    f.open(&still, &s_still, elsewhere).await;
    let by_key_pk = by_key.public_key().to_bytes();
    let by_addr_pk = by_addr.public_key().to_bytes();
    assert_eq!(cancel_in_tx(&f, CancelTarget::Pubkey(&by_key_pk)).await, 1);
    let target = CancelTarget::Schedule {
        author: &by_addr_pk,
        schedule_id: &s_addr,
        generation: 1,
    };
    assert_eq!(cancel_in_tx(&f, target).await, 1);
    assert_eq!(
        cancel_in_tx(&f, CancelTarget::Channel(other_channel)).await,
        2
    );

    for (who, schedule, state) in [
        (&author, &s_author, "author_cancelled"),
        (&author, &s_failed, "failed"),
        (&author, &s_missed, "missed"),
        (&author, &s_sent, "sent"),
        (&by_key, &s_key, "cancelled"),
        (&by_addr, &s_addr, "cancelled"),
    ] {
        assert_eq!(f.state(who, schedule).await, state);
        assert_eq!(
            row_channel(&f, f.community, who, schedule).await,
            Some(channel),
            "{state} keeps its channel key"
        );
    }
    for (who, schedule) in [(&by_chan, &s_chan), (&still, &s_still)] {
        assert_eq!(f.state(who, schedule).await, "cancelled");
        assert_eq!(
            row_channel(&f, f.community, who, schedule).await,
            Some(other_channel),
            "a channel cancellation keeps the key it selected by"
        );
    }

    // The channel cancellation selects pending rows only: the ended rows that
    // keep their key are not cancelled a second time.
    assert_eq!(cancel_in_tx(&f, CancelTarget::Channel(channel)).await, 0);
    assert_eq!(f.state(&author, &s_sent).await, "sent");
}

/// The disconnect sweep ends a fenced send and keeps its channel key.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn disconnect_sweep_keeps_the_channel_key() {
    let f = fixture().await;
    let owner = Keys::generate();
    let owner_pk = owner.public_key().to_bytes();
    let issuer = format!("https://issuer-key-{}.example", Uuid::new_v4().simple());
    let cutoff: i64 = 1_800_000_000;
    let now = f.db.storage_clock_now().await.expect("storage clock");
    let schedule = schedule_id();
    let (_, outcome) = store_gen1(
        &f.db,
        f.community,
        &owner,
        &schedule,
        ACTIVE,
        Some(fi_ctx(&issuer, (cutoff, 0), now, None)),
        T,
    )
    .await;
    assert_eq!(outcome, InstructionOutcome::Stored);
    assert_eq!(
        f.db.claim_nip_fi_disconnect(
            NipFiDisconnectMode::Enforce,
            &disconnect_claim(&issuer, "jti-key", owner_pk, Some(cutoff), now.0 + 60, 0, 1),
        )
        .await
        .expect("record disconnect"),
        NipFiClaimOutcome::Claimed
    );
    let swept =
        f.db.cancel_disconnected_schedules(ENFORCE_ONLY, now.0, None, 100)
            .await
            .expect("sweep");
    assert!(swept.cancelled >= 1);
    assert_eq!(f.state(&owner, &schedule).await, "cancelled");
    assert_eq!(
        row_channel(&f, f.community, &owner, &schedule).await,
        Some(ACTIVE.channel_id)
    );
}

/// A mixed fleet: an older build still clears the key when it ends a schedule.
/// Readers do not look at the key of an ended row, so such a row still waits
/// for its status, takes the status, and expires like one that kept its key.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn ended_rows_with_a_cleared_key_behave_like_keyed_ones() {
    let f = fixture().await;
    let (kept, cleared) = (Keys::generate(), Keys::generate());
    let (s_kept, s_cleared) = (schedule_id(), schedule_id());
    f.open(&kept, &s_kept, ACTIVE).await;
    f.open(&cleared, &s_cleared, ACTIVE).await;

    let mut tx =
        f.db.begin_event_write_transaction(crate::WriteScope::Home(f.community))
            .await
            .unwrap();
    let n = cancel_schedules_in_transaction(
        &mut tx,
        CancelTarget::Channel(ACTIVE.channel_id),
        "channel_deleted",
        T,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(n, 2);
    // What a build from before this change leaves behind.
    sqlx::query(
        "UPDATE scheduled_sends SET channel_id = NULL \
         WHERE community_id = $1 AND schedule_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&s_cleared)
    .execute(f.db.pool())
    .await
    .unwrap();
    assert_eq!(
        row_channel(&f, f.community, &cleared, &s_cleared).await,
        None
    );

    let waiting: Vec<String> =
        f.db.schedules_awaiting_status(T, i64::MAX)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.community_id == f.community)
            .map(|row| row.schedule_id)
            .collect();
    assert_eq!(waiting.len(), 2);
    for (who, schedule) in [(&kept, &s_kept), (&cleared, &s_cleared)] {
        let status = status_event(&Keys::generate(), who, schedule);
        assert!(
            f.db.store_cancellation_status(
                f.community,
                &who.public_key().to_bytes(),
                schedule,
                &status,
            )
            .await
            .unwrap()
        );
    }
    f.db.expire_schedules(T, T).await.unwrap();
    for (who, schedule) in [(&kept, &s_kept), (&cleared, &s_cleared)] {
        assert_eq!(
            f.db.schedule_head(f.community, &who.public_key().to_bytes(), schedule)
                .await
                .unwrap(),
            None,
            "an ended row expires whatever its key"
        );
    }
}
