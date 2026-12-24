//! Postgres-backed worker tests for [`cancel_ungranted_pass`] and
//! [`cancel_ungranted_pass_bounded`]: multi-page draining, batch-cap stopping,
//! and cancellation.

use buzz_core::kind::KIND_SCHEDULE_INSTRUCTION;
use buzz_db::nip_fi_virtual::NipFiAllowlistMutation;
use buzz_db::Scope;
use nostr::Keys;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::group_state_postgres_tests::create_channel;
use super::ingest::{
    ingest_event_with_deferred_admission, DeferredActionAdmission, DeferredNipFi, HttpAuthMethod,
    IngestAuth,
};
use super::scheduled_release::{cancel_ungranted_pass, cancel_ungranted_pass_bounded};
use super::scheduled_send_postgres_tests::{bench, new_address, signed, Bench};

async fn setup_virtual_allowlist(b: &Bench) -> (Scope, Keys, String) {
    let scope = Scope::Home(b.f.tenant.community());
    let owner = Keys::generate();
    assert!(
        b.f.state
            .db
            .add_relay_member(
                scope.clone(),
                &owner.public_key().to_hex(),
                "owner",
                None,
                &b.f.state.relay_keypair,
            )
            .await
            .expect("add community owner")
            .outcome
    );
    b.f.state
        .db
        .set_nip_fi_allowlist_enabled(scope.clone(), b.f.tenant.host(), true)
        .await
        .expect("enable virtual allowlist")
        .expect("active community");
    let issuer = format!(
        "{}https://{}",
        buzz_core::nip_fi::VIRTUAL_ISSUER_PREFIX,
        b.f.tenant.host()
    );
    (scope, owner, issuer)
}

async fn edit_virtual_grant(
    b: &Bench,
    scope: &Scope,
    owner: &Keys,
    target: &Keys,
    cmd_id: u8,
    add: bool,
) -> Option<i64> {
    let (_, outcome) =
        b.f.state
            .db
            .mutate_nip_fi_allowlist(
                scope.clone(),
                owner.public_key().as_bytes(),
                target.public_key().as_bytes(),
                &[cmd_id; 32],
                b.now as u64,
                add,
            )
            .await
            .expect("allowlist edit");
    assert!(
        matches!(outcome, NipFiAllowlistMutation::Applied { .. }),
        "expected allowlist mutation to apply"
    );
    b.f.state
        .db
        .nip_fi_virtual_grant(scope.clone(), target.public_key().as_bytes())
        .await
        .expect("read virtual grant")
}

async fn enqueue_virtual_schedule(
    b: &Bench,
    author: &Keys,
    channel: Uuid,
    issuer: &str,
    grant_generation: i64,
    text: &str,
) -> String {
    let due = b.now + 300;
    let channel_str = channel.to_string();
    let message = signed(author, 9, due, &[&["h", channel_str.as_str()]], text);
    let plaintext = serde_json::to_string(&message).expect("serialize message");
    let schedule_id = new_address();
    let not_before = due.to_string();
    let instruction = signed(
        author,
        KIND_SCHEDULE_INSTRUCTION,
        b.now,
        &[
            &["d", schedule_id.as_str()],
            &["not_before", not_before.as_str()],
            &["generation", "1"],
        ],
        &plaintext,
    );
    let auth = IngestAuth::Http {
        pubkey: author.public_key(),
        scopes: buzz_auth::Scope::all_non_admin(),
        auth_method: HttpAuthMethod::Nip98,
        issuer: None,
    };
    let deferred = DeferredActionAdmission {
        nip_fi: Some(DeferredNipFi {
            device_primary: None,
            issuer: issuer.to_owned(),
            iat_secs: b.now - 10,
            iat_nanos: 0,
            admitted_at_mono: Some(std::time::Instant::now()),
            admitted_at_storage: None,
            owner: None,
            virtual_issuer: true,
            grant_generation: Some(grant_generation),
            authority_deadline: None,
        }),
        nip_oa_auth_tag: None,
        admitted_owner: None,
    };
    let result = ingest_event_with_deferred_admission(
        &b.f.state,
        &b.f.tenant,
        instruction,
        auth,
        Some(deferred),
    )
    .await
    .expect("enqueue virtual schedule");
    assert!(result.accepted, "schedule not accepted: {}", result.message);
    schedule_id
}

async fn schedule_state(b: &Bench, author: &Keys, schedule_id: &str) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT state, reason FROM scheduled_sends
         WHERE community_id = $1 AND author = $2 AND schedule_id = $3",
    )
    .bind(b.f.tenant.community().as_uuid())
    .bind(author.public_key().as_bytes().as_slice())
    .bind(schedule_id)
    .fetch_one(b.f.state.db.pool())
    .await
    .expect("schedule row")
}

/// `cancel_ungranted_pass_bounded` cancels retired virtual schedules across
/// multiple pages, stops when `max_batches` is reached, leaves still-granted
/// schedules untouched, and drains remaining rows on a subsequent pass; the
/// production default `cancel_ungranted_pass` drains retired rows end to end.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn cancel_ungranted_pass_paginates_across_batches_and_respects_batch_cap() {
    let b = bench().await;
    let (scope, owner, issuer) = setup_virtual_allowlist(&b).await;
    let control_author = Keys::generate();
    let control_channel = create_channel(&b.f.state, &b.f.tenant, &control_author, &[]).await;

    let g_retired = edit_virtual_grant(&b, &scope, &owner, &b.author, 1, true)
        .await
        .expect("grant retired author");
    let g_control = edit_virtual_grant(&b, &scope, &owner, &control_author, 2, true)
        .await
        .expect("grant control author");

    let mut retired_ids = Vec::with_capacity(5);
    for i in 0..5 {
        retired_ids.push(
            enqueue_virtual_schedule(
                &b,
                &b.author,
                b.channel,
                &issuer,
                g_retired,
                &format!("r-{i}"),
            )
            .await,
        );
    }
    let control_id = enqueue_virtual_schedule(
        &b,
        &control_author,
        control_channel,
        &issuer,
        g_control,
        "control",
    )
    .await;

    // Retire b.author's grant; control_author stays current.
    assert_eq!(
        edit_virtual_grant(&b, &scope, &owner, &b.author, 3, false).await,
        None
    );

    // First bounded pass: 2 pages of size 2 = 4 of 5 retired rows cancelled.
    let cancel = CancellationToken::new();
    cancel_ungranted_pass_bounded(&b.f.state, b.now, 2, 2, &cancel)
        .await
        .expect("bounded pass 1");

    let mut cancelled_after_pass1 = 0usize;
    let mut pending_after_pass1 = 0usize;
    for id in &retired_ids {
        match schedule_state(&b, &b.author, id).await {
            (s, Some(r)) if s == "cancelled" && r == "disconnected" => cancelled_after_pass1 += 1,
            (s, None) if s == "pending" => pending_after_pass1 += 1,
            other => panic!("unexpected state for {id}: {other:?}"),
        }
    }
    assert_eq!(
        (cancelled_after_pass1, pending_after_pass1),
        (4, 1),
        "2 batches of size 2 must cancel 4 of 5 rows and stop at max_batches"
    );
    assert_eq!(
        schedule_state(&b, &control_author, &control_id).await,
        ("pending".to_owned(), None),
        "still-granted schedule must remain pending"
    );

    // Second bounded pass drains the 5th retired row.
    cancel_ungranted_pass_bounded(&b.f.state, b.now, 2, 2, &cancel)
        .await
        .expect("bounded pass 2");
    for id in &retired_ids {
        assert_eq!(
            schedule_state(&b, &b.author, id).await,
            ("cancelled".to_owned(), Some("disconnected".to_owned())),
            "second pass must drain remaining retired row {id}"
        );
    }
    assert_eq!(
        schedule_state(&b, &control_author, &control_id).await,
        ("pending".to_owned(), None)
    );

    // Retire control_author and exercise the default production wrapper.
    assert_eq!(
        edit_virtual_grant(&b, &scope, &owner, &control_author, 4, false).await,
        None
    );
    cancel_ungranted_pass(&b.f.state, b.now, &cancel)
        .await
        .expect("default cancel_ungranted_pass");
    assert_eq!(
        schedule_state(&b, &control_author, &control_id).await,
        ("cancelled".to_owned(), Some("disconnected".to_owned()))
    );
}

/// A cancelled `CancellationToken` stops `cancel_ungranted_pass` before
/// sweeping any pending retired virtual schedules; a subsequent uncancelled
/// pass drains them.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn cancel_ungranted_pass_stops_before_sweeping_when_cancelled() {
    let b = bench().await;
    let (scope, owner, issuer) = setup_virtual_allowlist(&b).await;
    let generation = edit_virtual_grant(&b, &scope, &owner, &b.author, 1, true)
        .await
        .expect("grant author");

    let mut ids = Vec::with_capacity(3);
    for i in 0..3 {
        ids.push(
            enqueue_virtual_schedule(
                &b,
                &b.author,
                b.channel,
                &issuer,
                generation,
                &format!("c-{i}"),
            )
            .await,
        );
    }
    assert_eq!(
        edit_virtual_grant(&b, &scope, &owner, &b.author, 2, false).await,
        None
    );

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    cancel_ungranted_pass(&b.f.state, b.now, &cancelled)
        .await
        .expect("cancelled pass returns Ok");
    for id in &ids {
        assert_eq!(
            schedule_state(&b, &b.author, id).await,
            ("pending".to_owned(), None),
            "cancelled token must sweep 0 rows ({id})"
        );
    }

    cancel_ungranted_pass(&b.f.state, b.now, &CancellationToken::new())
        .await
        .expect("uncancelled pass drains");
    for id in &ids {
        assert_eq!(
            schedule_state(&b, &b.author, id).await,
            ("cancelled".to_owned(), Some("disconnected".to_owned())),
            "uncancelled pass must drain {id}"
        );
    }
}

/// `run_pass` sweeps ungranted virtual schedules even when `BUZZ_NIP_FI_MODE=off`
/// (before `not_before` comes due), and both partial virtual-grant indexes exist
/// in the migrated schema.
/// Mutation: gating `cancel_ungranted_pass` on `mode.evaluates()` leaves the
/// schedule `"pending"` in `Off` mode → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn run_pass_sweeps_ungranted_virtual_schedules_in_off_mode_with_partial_indexes() {
    let b = bench().await;
    assert!(
        b.f.state.config.nip_fi.mode.is_off(),
        "bench defaults to Off mode"
    );
    let (scope, owner, issuer) = setup_virtual_allowlist(&b).await;
    let g1 = edit_virtual_grant(&b, &scope, &owner, &b.author, 1, true)
        .await
        .expect("grant author");
    let id = enqueue_virtual_schedule(&b, &b.author, b.channel, &issuer, g1, "off-mode").await;
    assert_eq!(
        edit_virtual_grant(&b, &scope, &owner, &b.author, 2, false).await,
        None
    );

    // `not_before` is `b.now + 300`, so release itself cannot touch it; only
    // `cancel_ungranted_pass` running in Off mode cancels it now.
    super::scheduled_release::run_pass(&b.f.state, &|| b.now, false)
        .await
        .expect("run_pass in Off mode");
    assert_eq!(
        schedule_state(&b, &b.author, &id).await,
        ("cancelled".to_owned(), Some("disconnected".to_owned())),
        "Off-mode run_pass must sweep retired virtual schedules"
    );

    for index in [
        "idx_scheduled_sends_pending_virtual_grant",
        "idx_agent_grant_admissions_active_virtual_grant",
    ] {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = 'public' AND indexname = $1)",
        )
        .bind(index)
        .fetch_one(b.f.state.db.pool())
        .await
        .expect("query pg_indexes");
        assert!(present, "expected partial index {index}");
    }
}
