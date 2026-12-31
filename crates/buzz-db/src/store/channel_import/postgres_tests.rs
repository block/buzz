//! PostgreSQL regression tests for channel import sessions, replica-fence
//! writer-probe routing, private-to-open refusal, activity rebuild ordering,
//! NIP-FI disconnect enforcement, transactional moderation, TTL rejection,
//! re-imports of changed and deleted messages, and live reply-parent validation.

use super::*;
use crate::channel::ChannelUpdate;
use crate::nip_fi_disconnect::{NipFiClaimOutcome, NipFiCommandClaim};
use crate::runtime::{ChannelScoped, RouteDecision, RoutePredicate};
use crate::scheduled_send::{NipFiAdmissionContext, NipFiAdmissionTime};
use buzz_core::channel::{ChannelType, ChannelVisibility};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::postgres::PgPoolOptions;

struct Fixture {
    db: Db,
    community: CommunityId,
    channel_id: Uuid,
    owner_key: [u8; 32],
    relay_keys: Keys,
}

async fn fixture() -> Fixture {
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .connect(&crate::test_support::database_url())
        .await
        .expect("test database");
    drop(futures_util::future::join_all((0..16).map(|_| pool.acquire())).await);

    let community_uuid = Uuid::new_v4();
    let community = CommunityId::from_uuid(community_uuid);
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community_uuid)
        .bind(format!("import-{}.example", community_uuid.simple()))
        .execute(&pool)
        .await
        .expect("community");

    let owner = Keys::generate();
    let owner_key = owner.public_key().to_bytes();
    crate::user::ensure_user(&pool, community, &owner_key)
        .await
        .expect("owner user");

    let channel_id = Uuid::new_v4();
    crate::channel::create_channel_with_id(
        &pool,
        community,
        channel_id,
        "import-test",
        ChannelType::Stream,
        ChannelVisibility::Open,
        None,
        &owner_key,
        None,
        &[],
    )
    .await
    .expect("create stream channel");

    Fixture {
        db: Db::from_pools(pool.clone(), pool),
        community,
        channel_id,
        owner_key,
        relay_keys: Keys::generate(),
    }
}

fn auth_for<'a>(pubkey: &'a [u8; 32]) -> ChannelImportAuth<'a> {
    ChannelImportAuth {
        requester_pubkey: pubkey,
        allow_operator_override: false,
        nip_fi: None,
        nip_fi_modes: &[],
    }
}

fn signed_msg(keys: &Keys, channel_id: Uuid, created_at: i64, content: &str) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .tags([Tag::parse(["h", &channel_id.to_string()]).expect("h tag")])
        .custom_created_at(Timestamp::from(created_at as u64))
        .sign_with_keys(keys)
        .expect("sign kind 9")
}

/// An imported event as the relay signs it, with the tags a later import finds
/// it by.
fn signed_imported_msg(
    f: &Fixture,
    session: &ChannelImportSession,
    source_message_id: &str,
    created_at: i64,
    content: &str,
) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .tags([
            Tag::parse(["h", &session.channel_id.to_string()]).expect("h tag"),
            Tag::parse([
                buzz_core::attention::IMPORT_SOURCE_TAG,
                session.source_namespace.as_str(),
            ])
            .expect("import source tag"),
            Tag::parse([
                IMPORT_CHANNEL_TAG,
                session.source_channel_discriminator().as_str(),
            ])
            .expect("import channel tag"),
            Tag::parse([IMPORT_ID_TAG, source_message_id]).expect("import id tag"),
        ])
        .custom_created_at(Timestamp::from(created_at as u64))
        .sign_with_keys(&f.relay_keys)
        .expect("sign imported kind 9")
}

async fn route_covered_channel(
    db: &Db,
    community: CommunityId,
    channel_id: Uuid,
    upper: DateTime<Utc>,
) -> bool {
    let proof = ChannelScoped::from_channel_id(community, channel_id).expect("channel proof");
    let decision = db
        .route_read(
            "channel_window",
            RoutePredicate::Covered { upper, proof },
            crate::observability::ReaderOperation::SubscriptionHistory,
        )
        .await
        .expect("route_read");
    matches!(decision, RouteDecision::Writer)
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn session_lifecycle_warmup_nested_threads_retry_and_route_read_pin() {
    let f = fixture().await;
    let auth = auth_for(&f.owner_key);
    let scope = Scope::Channel(f.community, f.channel_id);

    // Create a second quiet channel in the same community to verify per-channel pin isolation.
    let quiet_channel_id = Uuid::new_v4();
    crate::channel::create_channel_with_id(
        f.db.pool(),
        f.community,
        quiet_channel_id,
        "quiet-channel",
        ChannelType::Stream,
        ChannelVisibility::Open,
        None,
        &f.owner_key,
        None,
        &[],
    )
    .await
    .expect("quiet channel");

    // Before any import: probe opens the fence and covered reads route to the replica.
    let entry_before = crate::replica_fence::probe_once(f.db.pool(), f.db.fence())
        .await
        .expect("probe before import");
    let old_cursor = entry_before.fence_wall - chrono::Duration::seconds(60);
    assert!(
        !route_covered_channel(&f.db, f.community, f.channel_id, old_cursor).await,
        "covered read should route to replica before import"
    );

    let session =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C100".into(),
                source_channel_name: "eng".into(),
                total_messages: 3,
                require_private_target: false,
            },
        )
        .await
        .expect("start session");
    assert_eq!(session.status, ImportSessionStatus::WarmingUp);

    // After probe sees the active session, route_read pins ONLY the importing
    // channel to the writer while keeping the quiet channel on the replica.
    crate::replica_fence::probe_once(f.db.pool(), f.db.fence())
        .await
        .expect("probe during import");
    assert!(
        route_covered_channel(&f.db, f.community, f.channel_id, old_cursor).await,
        "route_read must pin importing channel to writer"
    );
    assert!(
        !route_covered_channel(&f.db, f.community, quiet_channel_id, old_cursor).await,
        "route_read must keep non-importing channel in same community on replica"
    );

    // Second start on the same active channel must return ChannelImportConflict.
    let second_start_err =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C100".into(),
                source_channel_name: "eng".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect_err("second active session on same channel must conflict");
    assert!(matches!(
        second_start_err,
        DbError::ChannelImportConflict(_)
    ));

    // Batch 1 before warm_until elapsed returns WarmingUp (425 Too Early).
    let early =
        f.db.preflight_channel_import_batch(scope.clone(), session.id, &auth, 1, [1u8; 32])
            .await
            .expect("preflight warmup check");
    assert!(matches!(early, BatchPreflightOutcome::WarmingUp { .. }));

    // Fast-forward warm_until into the past.
    sqlx::query(
        "UPDATE channel_import_jobs SET warm_until = NOW() - interval '1 second' \
         WHERE community_id = $1 AND channel_id = $2 AND id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("fast-forward warmup");

    // Commit batch 1 with root + depth-1 reply + media publication hash.
    let root_ts = 1_700_000_100i64;
    let reply1_ts = 1_700_000_200i64;
    let root_ev = signed_imported_msg(&f, &session, "m1", root_ts, "root");
    let reply1_ev = signed_imported_msg(&f, &session, "m2", reply1_ts, "reply 1");
    let root_id = root_ev.id.as_bytes().to_vec();
    let reply1_id = reply1_ev.id.as_bytes().to_vec();
    let media_hash = "a".repeat(64);

    let b1 =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            1,
            [1u8; 32],
            PreparedImportBatch {
                items: vec![
                    PreparedImportItem {
                        source_message_id: "m1".into(),
                        event: root_ev,
                        thread_meta: None,
                    },
                    PreparedImportItem {
                        source_message_id: "m2".into(),
                        event: reply1_ev,
                        thread_meta: Some(ImportedThreadMeta {
                            parent_event_id: Some(root_id.clone()),
                            parent_event_created_at: DateTime::from_timestamp(root_ts, 0),
                            root_event_id: Some(root_id.clone()),
                            root_event_created_at: DateTime::from_timestamp(root_ts, 0),
                            depth: 1,
                            broadcast: false,
                        }),
                    },
                ],
                media_publication_hashes: vec![media_hash.clone()],
            },
        )
        .await
        .expect("commit batch 1");
    let BatchCommitOutcome::Committed {
        session: s1,
        newly_inserted,
    } = b1
    else {
        panic!("expected Committed, got {b1:?}");
    };
    assert_eq!(newly_inserted, 2);
    assert_eq!(s1.imported_messages, 2);
    assert_eq!(s1.imported_threads, 1);

    let published: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM media_publications WHERE community_id = $1 AND sha256 = $2)",
    )
    .bind(f.community.as_uuid())
    .bind(&media_hash)
    .fetch_one(f.db.pool())
    .await
    .expect("media publication check");
    assert!(published);

    // Exact retry returns DuplicateAck; mismatched sequence returns SequenceConflict.
    let dup =
        f.db.preflight_channel_import_batch(scope.clone(), session.id, &auth, 1, [1u8; 32])
            .await
            .expect("duplicate ack");
    assert!(matches!(dup, BatchPreflightOutcome::DuplicateAck { .. }));

    let conflict =
        f.db.preflight_channel_import_batch(scope.clone(), session.id, &auth, 3, [3u8; 32])
            .await
            .expect("conflict");
    assert!(matches!(
        conflict,
        BatchPreflightOutcome::SequenceConflict { expected_seq: 2 }
    ));

    // Batch 2 replies to m2 (which is itself a reply to m1) -> verifies preflight ancestry resolution.
    let pre2 =
        f.db.preflight_channel_import_batch(scope.clone(), session.id, &auth, 2, [2u8; 32])
            .await
            .expect("preflight batch 2");
    assert!(matches!(pre2, BatchPreflightOutcome::Ready { .. }));
    let imported =
        f.db.lookup_imported_channel_messages(scope.clone(), &session, &["m2".into()])
            .await
            .expect("look up m2");
    let p = imported.get("m2").expect("m2 mapped");
    assert!(p.is_live);
    assert_eq!(p.event_id.as_slice(), reply1_id.as_slice());
    assert_eq!(
        p.root_event_id.as_ref().map(|id| id.as_slice()),
        Some(root_id.as_slice())
    );
    assert_eq!(p.depth, 1);

    let reply2_ts = 1_700_000_300i64;
    let reply2_ev = signed_imported_msg(&f, &session, "m3", reply2_ts, "nested reply 2");
    let b2 =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            2,
            [2u8; 32],
            PreparedImportBatch {
                items: vec![PreparedImportItem {
                    source_message_id: "m3".into(),
                    event: reply2_ev,
                    thread_meta: Some(ImportedThreadMeta {
                        parent_event_id: Some(p.event_id.to_vec()),
                        parent_event_created_at: Some(p.created_at),
                        root_event_id: p.root_event_id.map(|id| id.to_vec()),
                        root_event_created_at: p.root_created_at,
                        depth: p.depth + 1,
                        broadcast: false,
                    }),
                }],
                media_publication_hashes: Vec::new(),
            },
        )
        .await
        .expect("commit batch 2");
    assert!(matches!(
        b2,
        BatchCommitOutcome::Committed {
            newly_inserted: 1,
            ..
        }
    ));

    // Verify both descendant_count and historical last_reply_at on root & parent.
    let (root_descendants, root_last_reply): (i32, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT descendant_count, last_reply_at FROM thread_metadata \
         WHERE community_id = $1 AND event_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&root_id)
    .fetch_one(f.db.pool())
    .await
    .expect("root metadata");
    assert_eq!(root_descendants, 2);
    assert_eq!(root_last_reply, DateTime::from_timestamp(reply1_ts, 0));

    let parent_last_reply: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT last_reply_at FROM thread_metadata WHERE community_id = $1 AND event_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&reply1_id)
    .fetch_one(f.db.pool())
    .await
    .expect("reply1 metadata");
    assert_eq!(parent_last_reply, DateTime::from_timestamp(reply2_ts, 0));

    // Finish session; aborting a completed session returns ChannelImportConflict.
    let done =
        f.db.finish_channel_import_session(
            scope.clone(),
            session.id,
            &auth,
            ImportSessionStatus::Completed,
        )
        .await
        .expect("complete");
    assert_eq!(done.status, ImportSessionStatus::Completed);
    let abort_completed_err =
        f.db.finish_channel_import_session(scope, session.id, &auth, ImportSessionStatus::Aborted)
            .await
            .expect_err("aborting completed session must conflict");
    assert!(matches!(
        abort_completed_err,
        DbError::ChannelImportConflict(_)
    ));

    // Move completed_at strictly before the writer clock minus FENCE_CLOCK_MARGIN_SECS,
    // probe once, and confirm route_read unpins back to the replica.
    sqlx::query(
        "UPDATE channel_import_jobs \
         SET completed_at = clock_timestamp() - interval '30 seconds', \
             updated_at = clock_timestamp() - interval '30 seconds' \
         WHERE community_id = $1 AND channel_id = $2 AND id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("age completed_at past margin");
    crate::replica_fence::probe_once(f.db.pool(), f.db.fence())
        .await
        .expect("probe after completion");
    assert!(
        !route_covered_channel(&f.db, f.community, f.channel_id, old_cursor).await,
        "route_read must unpin back to replica once heartbeat passes completed_at + margin"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_rebuild_after_import_preserves_newer_live_head() {
    let f = fixture().await;
    let auth = auth_for(&f.owner_key);
    let scope = Scope::Channel(f.community, f.channel_id);

    // Insert one live recent message (received_at = NOW()).
    let live_ts = Utc::now().timestamp() - 60;
    let live_ev = signed_msg(&f.relay_keys, f.channel_id, live_ts, "live today message");
    sqlx::query(
        "INSERT INTO events \
             (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id) \
         VALUES ($1, $2, $3, $4, 9, $5, $6, $7, NOW(), $8)",
    )
    .bind(f.community.as_uuid())
    .bind(live_ev.id.as_bytes().as_slice())
    .bind(live_ev.pubkey.to_bytes().as_slice())
    .bind(DateTime::from_timestamp(live_ts, 0).expect("live ts"))
    .bind(serde_json::to_value(&live_ev.tags).expect("tags"))
    .bind(&live_ev.content)
    .bind(live_ev.sig.serialize().as_slice())
    .bind(f.channel_id)
    .execute(f.db.pool())
    .await
    .expect("insert live event");

    // Import an older historical Slack post AFTER the live post arrived.
    let session =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C-ACT".into(),
                source_channel_name: "activity".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect("start");
    sqlx::query(
        "UPDATE channel_import_jobs SET warm_until = NOW() - interval '1 second' \
         WHERE community_id = $1 AND channel_id = $2 AND id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("warmup");

    let old_ts = 1_650_000_000i64;
    let old_ev = signed_imported_msg(&f, &session, "old-1", old_ts, "old slack history");
    f.db.commit_channel_import_batch(
        scope,
        session.id,
        &auth,
        1,
        [1u8; 32],
        PreparedImportBatch {
            items: vec![PreparedImportItem {
                source_message_id: "old-1".into(),
                event: old_ev.clone(),
                thread_meta: None,
            }],
            media_publication_hashes: Vec::new(),
        },
    )
    .await
    .expect("commit historical import");

    // Run activity rebuild (`warm_activity`) and verify the newer live post
    // stays the channel head (not the older imported message).
    f.db.warm_activity(f.community)
        .await
        .expect("warm_activity rebuild");

    let (head_id, head_text): (Vec<u8>, String) = sqlx::query_as(
        "SELECT head_id, head_text FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .fetch_one(f.db.pool())
    .await
    .expect("channel_heads row");
    assert_eq!(head_id.as_slice(), live_ev.id.as_bytes().as_slice());
    assert_eq!(head_text, "live today message");

    // Verify imported row's received_at matches its historical created_at.
    let imported_received_at: DateTime<Utc> =
        sqlx::query_scalar("SELECT received_at FROM events WHERE community_id = $1 AND id = $2")
            .bind(f.community.as_uuid())
            .bind(old_ev.id.as_bytes().as_slice())
            .fetch_one(f.db.pool())
            .await
            .expect("imported received_at");
    assert_eq!(
        imported_received_at,
        DateTime::from_timestamp(old_ts, 0).expect("old ts")
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn renewal_unanchored_rewarm_and_source_binding() {
    let f = fixture().await;
    let auth = auth_for(&f.owner_key);
    let scope = Scope::Channel(f.community, f.channel_id);

    let session =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C200".into(),
                source_channel_name: "ops".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect("start");

    // Simulate a crashed step-2 warmup anchor leaving the 1-hour placeholder:
    // resuming must detect the unanchored placeholder and re-anchor to ~75s.
    sqlx::query(
        "UPDATE channel_import_jobs \
         SET status = 'warming_up', \
             warm_until = clock_timestamp() + interval '3500 seconds' \
         WHERE community_id = $1 AND channel_id = $2 AND id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("simulate unanchored placeholder");

    let reanchored =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: Some(session.id),
                source_namespace: "slack".into(),
                source_channel_id: "C200".into(),
                source_channel_name: "ops".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect("reanchor placeholder");
    assert_eq!(reanchored.status, ImportSessionStatus::WarmingUp);
    assert!(
        reanchored.warm_until <= Utc::now() + chrono::Duration::seconds(IMPORT_WARMUP_SECS + 10),
        "resume must re-anchor stuck 1-hour warmup placeholder"
    );

    // Put session inside the commit margin (2s left) -> writer refuses with SessionExpired.
    sqlx::query(
        "UPDATE channel_import_jobs \
         SET warm_until = NOW() - interval '10 seconds', \
             session_expires_at = NOW() + interval '2 seconds' \
         WHERE community_id = $1 AND channel_id = $2 AND id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("move near expiry");

    let expired =
        f.db.preflight_channel_import_batch(scope.clone(), session.id, &auth, 1, [9u8; 32])
            .await
            .expect("preflight near expiry");
    assert!(matches!(expired, BatchPreflightOutcome::SessionExpired));

    // Resuming with a different source_channel_id must fail with InvalidData.
    let mismatch_err =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: Some(session.id),
                source_namespace: "slack".into(),
                source_channel_id: "C999".into(),
                source_channel_name: "wrong".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect_err("source channel mismatch on resume must fail");
    assert!(matches!(mismatch_err, DbError::InvalidData(_)));

    // Resuming with matching source re-arms post-commit warmup.
    let resumed =
        f.db.start_or_resume_channel_import_session(
            scope,
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: Some(session.id),
                source_namespace: "slack".into(),
                source_channel_id: "C200".into(),
                source_channel_name: "ops".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect("resume");
    assert_eq!(resumed.status, ImportSessionStatus::WarmingUp);
    assert!(resumed.warm_until > Utc::now() + chrono::Duration::seconds(60));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleted_parent_returns_stale() {
    let f = fixture().await;
    let auth = auth_for(&f.owner_key);
    let scope = Scope::Channel(f.community, f.channel_id);

    let session =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C300".into(),
                source_channel_name: "dev".into(),
                total_messages: 2,
                require_private_target: false,
            },
        )
        .await
        .expect("start");
    sqlx::query(
        "UPDATE channel_import_jobs SET warm_until = NOW() - interval '1 second' \
         WHERE community_id = $1 AND channel_id = $2 AND id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("warmup");

    let root_ts = 1_700_000_500i64;
    let root_ev = signed_imported_msg(&f, &session, "dup-id", root_ts, "orig");
    let root_id = root_ev.id.as_bytes().to_vec();
    f.db.commit_channel_import_batch(
        scope.clone(),
        session.id,
        &auth,
        1,
        [1u8; 32],
        PreparedImportBatch {
            items: vec![PreparedImportItem {
                source_message_id: "dup-id".into(),
                event: root_ev,
                thread_meta: None,
            }],
            media_publication_hashes: Vec::new(),
        },
    )
    .await
    .expect("batch 1");

    // Soft-delete root event: the lookup reports `is_live == false`;
    // attempting to commit thread_meta targeting the tombstone returns ParentStale.
    sqlx::query("UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(&root_id)
        .execute(f.db.pool())
        .await
        .expect("soft-delete root");

    let pre =
        f.db.preflight_channel_import_batch(scope.clone(), session.id, &auth, 2, [3u8; 32])
            .await
            .expect("preflight after delete");
    assert!(matches!(pre, BatchPreflightOutcome::Ready { .. }));
    let imported =
        f.db.lookup_imported_channel_messages(scope.clone(), &session, &["dup-id".into()])
            .await
            .expect("look up after delete");
    let p = imported.get("dup-id").expect("mapped");
    assert!(
        !p.is_live,
        "soft-deleted parent must report is_live = false"
    );

    let reply_ev = signed_imported_msg(&f, &session, "reply-1", root_ts + 2, "reply to deleted");
    let stale =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            2,
            [3u8; 32],
            PreparedImportBatch {
                items: vec![PreparedImportItem {
                    source_message_id: "reply-1".into(),
                    event: reply_ev,
                    thread_meta: Some(ImportedThreadMeta {
                        parent_event_id: Some(p.event_id.to_vec()),
                        parent_event_created_at: Some(p.created_at),
                        root_event_id: Some(p.event_id.to_vec()),
                        root_event_created_at: Some(p.created_at),
                        depth: 1,
                        broadcast: false,
                    }),
                }],
                media_publication_hashes: Vec::new(),
            },
        )
        .await
        .expect("stale parent returns ParentStale outcome");
    assert!(matches!(stale, BatchCommitOutcome::ParentStale));

    // Degrading the orphaned reply to a root (thread_meta: None) succeeds and advances seq.
    let degraded_ev = signed_imported_msg(&f, &session, "reply-1", root_ts + 2, "orphan degraded");
    let degraded =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            2,
            [4u8; 32],
            PreparedImportBatch {
                items: vec![PreparedImportItem {
                    source_message_id: "reply-1".into(),
                    event: degraded_ev,
                    thread_meta: None,
                }],
                media_publication_hashes: Vec::new(),
            },
        )
        .await
        .expect("degraded orphan reply must commit cleanly");
    assert!(matches!(
        degraded,
        BatchCommitOutcome::Committed {
            newly_inserted: 1,
            ..
        }
    ));

    // Concurrent soft-delete of a live parent:
    // commit_channel_import_batch must lock the existing root `FOR SHARE`,
    // wait for the concurrent delete to commit, observe `deleted_at IS NOT NULL`,
    // and return `BatchCommitOutcome::ParentStale` rather than committing a reply
    // against a deleted root.
    let live_root_ts = 1_700_000_600i64;
    let live_root_ev = signed_imported_msg(&f, &session, "live-root", live_root_ts, "live root");
    let live_root_id = live_root_ev.id.as_bytes().to_vec();
    let live_root_dt = DateTime::from_timestamp(live_root_ts, 0).unwrap();
    f.db.commit_channel_import_batch(
        scope.clone(),
        session.id,
        &auth,
        3,
        [5u8; 32],
        PreparedImportBatch {
            items: vec![PreparedImportItem {
                source_message_id: "live-root".into(),
                event: live_root_ev,
                thread_meta: None,
            }],
            media_publication_hashes: Vec::new(),
        },
    )
    .await
    .expect("commit live root");

    let mut del_tx =
        f.db.pool()
            .begin()
            .await
            .expect("begin concurrent delete tx");
    sqlx::query("UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(&live_root_id)
        .execute(&mut *del_tx)
        .await
        .expect("hold row lock with pending delete");

    let db_clone = f.db.clone();
    let scope_clone = scope.clone();
    let owner_key = f.owner_key;
    let session_id = session.id;
    let child_ev = signed_imported_msg(
        &f,
        &session,
        "child-under-raced-root",
        live_root_ts + 5,
        "new reply",
    );
    let commit_task = tokio::spawn(async move {
        let task_auth = auth_for(&owner_key);
        db_clone
            .commit_channel_import_batch(
                scope_clone,
                session_id,
                &task_auth,
                4,
                [6u8; 32],
                PreparedImportBatch {
                    items: vec![PreparedImportItem {
                        source_message_id: "child-under-raced-root".into(),
                        event: child_ev,
                        thread_meta: Some(ImportedThreadMeta {
                            parent_event_id: Some(live_root_id.clone()),
                            parent_event_created_at: Some(live_root_dt),
                            root_event_id: Some(live_root_id),
                            root_event_created_at: Some(live_root_dt),
                            depth: 1,
                            broadcast: false,
                        }),
                    }],
                    media_publication_hashes: Vec::new(),
                },
            )
            .await
    });

    // Give the import batch a moment to block on `FOR SHARE` of the existing root,
    // then commit the soft-delete and verify `ParentStale` is returned.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    del_tx.commit().await.expect("commit concurrent delete");
    let raced = commit_task
        .await
        .expect("commit task join")
        .expect("raced parent returns ParentStale");
    assert!(matches!(raced, BatchCommitOutcome::ParentStale));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn privacy_private_to_open_refusal_nip_fi_moderation_and_abort_after_archive() {
    let f = fixture().await;
    let scope = Scope::Channel(f.community, f.channel_id);
    let owner_auth = auth_for(&f.owner_key);

    // Non-member receives uniform AccessDenied for both existing channel and unknown UUID.
    let outsider = Keys::generate().public_key().to_bytes();
    let outsider_auth = auth_for(&outsider);
    let err_existing =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &outsider_auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C1".into(),
                source_channel_name: "x".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect_err("outsider denied on existing channel");
    let unknown_ch = Uuid::new_v4();
    let err_missing =
        f.db.start_or_resume_channel_import_session(
            Scope::Channel(f.community, unknown_ch),
            &outsider_auth,
            StartImportSessionParams {
                channel_id: unknown_ch,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C1".into(),
                source_channel_name: "x".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect_err("outsider denied on unknown channel");
    assert!(matches!(err_existing, DbError::AccessDenied(_)));
    assert!(matches!(err_missing, DbError::AccessDenied(_)));

    // NIP-FI disconnect fence rejects start_or_resume_channel_import_session transactionally.
    let issuer = format!("https://idp-{}.example", f.community.as_uuid().simple());
    let jti = format!("jti-channel-import-{}", f.community.as_uuid().simple());
    let now_secs = Utc::now().timestamp();
    let claim_outcome =
        f.db.claim_nip_fi_disconnect(
            NipFiDisconnectMode::Enforce,
            &NipFiCommandClaim {
                issuer: &issuer,
                jti: &jti,
                ttl_secs: 300,
                target_pubkey: f.owner_key,
                revoke_through: Some(now_secs + 60),
                until_secs: now_secs + 3600,
                until_nanos: 0,
                active_capacity: 100,
                retained_capacity: 100,
                max_connection_lifetime_secs: 60,
            },
        )
        .await
        .expect("record nip_fi disconnect");
    assert_eq!(claim_outcome, NipFiClaimOutcome::Claimed);
    let fi_modes = [NipFiDisconnectMode::Enforce];
    let fi_auth = ChannelImportAuth {
        requester_pubkey: &f.owner_key,
        allow_operator_override: false,
        nip_fi: Some(NipFiAdmissionContext {
            issuer: &issuer,
            iat_secs: now_secs,
            iat_nanos: 0,
            admission: NipFiAdmissionTime::Exact(now_secs, 0),
            admission_owner: None,
            grant_generation: None,
            authority_deadline: None,
        }),
        nip_fi_modes: &fi_modes,
    };
    let fi_err =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &fi_auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C1".into(),
                source_channel_name: "x".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect_err("NIP-FI disconnected caller must be rejected");
    assert!(matches!(fi_err, DbError::ChannelImportDisconnected));

    // TTL channel is rejected.
    sqlx::query(
        "UPDATE channels SET ttl_seconds = 3600, ttl_deadline = NOW() + interval '1 hour' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .execute(f.db.pool())
    .await
    .expect("enable ttl");
    let ttl_err =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &owner_auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C1".into(),
                source_channel_name: "x".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect_err("TTL channel must be rejected");
    assert!(matches!(ttl_err, DbError::AccessDenied(_)));

    // Clear TTL, ban owner, verify moderation rejects even operator override.
    sqlx::query(
        "UPDATE channels SET ttl_seconds = NULL, ttl_deadline = NULL \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .execute(f.db.pool())
    .await
    .expect("clear ttl");
    sqlx::query(
        "INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) \
         VALUES ($1, $2, true, $2)",
    )
    .bind(f.community.as_uuid())
    .bind(f.owner_key.as_slice())
    .execute(f.db.pool())
    .await
    .expect("ban owner");
    let banned_op_auth = ChannelImportAuth {
        requester_pubkey: &f.owner_key,
        allow_operator_override: true,
        nip_fi: None,
        nip_fi_modes: &[],
    };
    let ban_err =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &banned_op_auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C1".into(),
                source_channel_name: "x".into(),
                total_messages: 1,
                require_private_target: false,
            },
        )
        .await
        .expect_err("banned operator must be refused transactionally");
    assert!(matches!(
        ban_err,
        DbError::ChannelImportRestricted {
            banned: true,
            own_banned: true
        }
    ));
    sqlx::query("DELETE FROM community_bans WHERE community_id = $1 AND pubkey = $2")
        .bind(f.community.as_uuid())
        .bind(f.owner_key.as_slice())
        .execute(f.db.pool())
        .await
        .expect("unban");

    // CRITICAL privacy guard: a solo-member private channel with a
    // `require_private_target = true` import MUST refuse private-to-open
    // via `update_channel` even after the session is aborted or completed.
    sqlx::query("UPDATE channels SET visibility = 'private' WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(f.channel_id)
        .execute(f.db.pool())
        .await
        .expect("set private");
    let priv_session =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &owner_auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "G1".into(),
                source_channel_name: "secret".into(),
                total_messages: 1,
                require_private_target: true,
            },
        )
        .await
        .expect("start private session");

    // Outsider cannot read earliest_channel_message_ts on private channel.
    let earliest_err =
        f.db.earliest_channel_message_ts(scope.clone(), &outsider, false)
            .await
            .expect_err("outsider denied earliest_channel_message_ts on private channel");
    assert!(matches!(earliest_err, DbError::AccessDenied(_)));

    // Non-member operator CAN read their own session via allow_operator_override = true.
    assert!(f
        .db
        .get_channel_import_session_for_reader(scope.clone(), priv_session.id, &outsider, false)
        .await
        .expect("non-member get")
        .is_none());
    assert!(f
        .db
        .get_channel_import_session_for_reader(scope.clone(), priv_session.id, &outsider, true)
        .await
        .expect("operator get")
        .is_some());

    // Archive the channel while the session is open, verify outsider abort gets
    // uniform NotFound (no job-existence oracle), and verify requester can still ABORT.
    let outsider_abort_err =
        f.db.finish_channel_import_session(
            scope.clone(),
            priv_session.id,
            &outsider_auth,
            ImportSessionStatus::Aborted,
        )
        .await
        .expect_err("outsider abort must return NotFound");
    assert!(matches!(outsider_abort_err, DbError::NotFound(_)));

    sqlx::query("UPDATE channels SET archived_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(f.channel_id)
        .execute(f.db.pool())
        .await
        .expect("archive channel");
    let aborted =
        f.db.finish_channel_import_session(
            scope.clone(),
            priv_session.id,
            &owner_auth,
            ImportSessionStatus::Aborted,
        )
        .await
        .expect("requester can abort open session even after channel archived");
    assert_eq!(aborted.status, ImportSessionStatus::Aborted);

    // Unarchive channel and attempt private-to-open as the sole member -> MUST BE REFUSED.
    sqlx::query("UPDATE channels SET archived_at = NULL WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(f.channel_id)
        .execute(f.db.pool())
        .await
        .expect("unarchive");
    let open_err = f
        .db
        .update_channel(
            scope,
            ChannelUpdate {
                visibility: Some("open".into()),
                ..Default::default()
            },
            &f.owner_key,
        )
        .await
        .expect_err("solo-member private channel with require_private_target import must refuse private-to-open");
    assert!(matches!(open_err, DbError::AccessDenied(_)));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn rejects_recent_future_and_untagged_imported_events() {
    let f = fixture().await;
    let auth = auth_for(&f.owner_key);
    let scope = Scope::Channel(f.community, f.channel_id);

    let session =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C-GATE".into(),
                source_channel_name: "gate".into(),
                total_messages: 3,
                require_private_target: false,
            },
        )
        .await
        .expect("start");
    sqlx::query(
        "UPDATE channel_import_jobs SET warm_until = NOW() - interval '1 second' \
         WHERE community_id = $1 AND channel_id = $2 AND id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("warmup");

    let now_ts = Utc::now().timestamp();
    // Yesterday's post (inside the 30-day unread catch-up window) must be rejected.
    let recent_ev = signed_imported_msg(&f, &session, "recent-1", now_ts - 86_400, "yesterday");
    let recent_err =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            1,
            [11u8; 32],
            PreparedImportBatch {
                items: vec![PreparedImportItem {
                    source_message_id: "recent-1".into(),
                    event: recent_ev,
                    thread_meta: None,
                }],
                media_publication_hashes: Vec::new(),
            },
        )
        .await
        .expect_err("recent import inside 30-day horizon must be rejected");
    assert!(matches!(recent_err, DbError::InvalidTimestamp(_)));

    // Future-dated post (+5 min) must be rejected.
    let future_ev = signed_imported_msg(&f, &session, "future-1", now_ts + 300, "future");
    let future_err =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            1,
            [12u8; 32],
            PreparedImportBatch {
                items: vec![PreparedImportItem {
                    source_message_id: "future-1".into(),
                    event: future_ev,
                    thread_meta: None,
                }],
                media_publication_hashes: Vec::new(),
            },
        )
        .await
        .expect_err("future import must be rejected");
    assert!(matches!(future_err, DbError::InvalidTimestamp(_)));

    // An event missing the `buzz:import-source` tag must be rejected so it can
    // never leak into activity repair or unread candidates.
    let untagged_ev = signed_msg(&f.relay_keys, f.channel_id, 1_650_000_000, "untagged");
    let untagged_err =
        f.db.commit_channel_import_batch(
            scope,
            session.id,
            &auth,
            1,
            [13u8; 32],
            PreparedImportBatch {
                items: vec![PreparedImportItem {
                    source_message_id: "untagged-1".into(),
                    event: untagged_ev,
                    thread_meta: None,
                }],
                media_publication_hashes: Vec::new(),
            },
        )
        .await
        .expect_err("untagged import must be rejected");
    assert!(matches!(untagged_err, DbError::InvalidData(_)));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_repair_excludes_imported_channel_and_thread_previews() {
    let f = fixture().await;
    let auth = auth_for(&f.owner_key);
    let scope = Scope::Channel(f.community, f.channel_id);

    let session =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &auth,
            StartImportSessionParams {
                channel_id: f.channel_id,
                resume_job_id: None,
                source_namespace: "slack".into(),
                source_channel_id: "C-EMPTY".into(),
                source_channel_name: "empty-import".into(),
                total_messages: 2,
                require_private_target: false,
            },
        )
        .await
        .expect("start");
    sqlx::query(
        "UPDATE channel_import_jobs SET warm_until = NOW() - interval '1 second' \
         WHERE community_id = $1 AND channel_id = $2 AND id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("warmup");

    let root_ts = 1_650_000_000i64;
    let root_dt = DateTime::from_timestamp(root_ts, 0).expect("root dt");
    let reply_ts = 1_650_000_100i64;
    let root_ev = signed_imported_msg(&f, &session, "imp-root", root_ts, "imported root");
    let reply_ev = signed_imported_msg(&f, &session, "imp-reply", reply_ts, "imported reply");
    let root_id = root_ev.id.as_bytes().to_vec();

    f.db.commit_channel_import_batch(
        scope,
        session.id,
        &auth,
        1,
        [21u8; 32],
        PreparedImportBatch {
            items: vec![
                PreparedImportItem {
                    source_message_id: "imp-root".into(),
                    event: root_ev,
                    thread_meta: None,
                },
                PreparedImportItem {
                    source_message_id: "imp-reply".into(),
                    event: reply_ev,
                    thread_meta: Some(ImportedThreadMeta {
                        parent_event_id: Some(root_id.clone()),
                        parent_event_created_at: Some(root_dt),
                        root_event_id: Some(root_id.clone()),
                        root_event_created_at: Some(root_dt),
                        depth: 1,
                        broadcast: false,
                    }),
                },
            ],
            media_publication_hashes: Vec::new(),
        },
    )
    .await
    .expect("commit historical root + reply");

    // In a channel with only imported messages (past the 30-day cutoff),
    // activity repair must NOT pick an imported preview as `channel_heads.head_id`.
    f.db.warm_activity(f.community)
        .await
        .expect("warm_activity on imported-only channel");
    let (head_id, head_text): (Option<Vec<u8>>, Option<String>) = sqlx::query_as(
        "SELECT head_id, head_text FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .fetch_one(f.db.pool())
    .await
    .expect("channel_heads row");
    assert!(
        head_id.is_none(),
        "imported root must not become channel preview"
    );
    assert!(head_text.is_none());

    // Now add a live reply on the imported thread root, warm activity, then
    // soft-delete the live reply and re-warm: thread repair must clear
    // `activity_id` rather than falling back to the imported reply.
    let live_reply_ts = Utc::now().timestamp() - 30;
    let live_reply_dt = DateTime::from_timestamp(live_reply_ts, 0).expect("live reply dt");
    let live_reply_ev = signed_msg(&f.relay_keys, f.channel_id, live_reply_ts, "live reply");
    sqlx::query(
        "INSERT INTO events \
             (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id) \
         VALUES ($1, $2, $3, $4, 9, $5, $6, $7, NOW(), $8)",
    )
    .bind(f.community.as_uuid())
    .bind(live_reply_ev.id.as_bytes().as_slice())
    .bind(live_reply_ev.pubkey.to_bytes().as_slice())
    .bind(live_reply_dt)
    .bind(serde_json::to_value(&live_reply_ev.tags).expect("tags"))
    .bind(&live_reply_ev.content)
    .bind(live_reply_ev.sig.serialize().as_slice())
    .bind(f.channel_id)
    .execute(f.db.pool())
    .await
    .expect("insert live reply");
    sqlx::query(
        "INSERT INTO thread_metadata \
             (community_id, event_created_at, event_id, channel_id, parent_event_id, \
              parent_event_created_at, root_event_id, root_event_created_at, depth, broadcast) \
         VALUES ($1, $2, $3, $4, $5, $6, $5, $6, 1, false)",
    )
    .bind(f.community.as_uuid())
    .bind(live_reply_dt)
    .bind(live_reply_ev.id.as_bytes().as_slice())
    .bind(f.channel_id)
    .bind(&root_id)
    .bind(root_dt)
    .execute(f.db.pool())
    .await
    .expect("insert live thread_metadata");

    f.db.warm_activity(f.community)
        .await
        .expect("warm_activity with live reply");
    let live_head: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT activity_id FROM thread_heads WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&root_id)
    .fetch_one(f.db.pool())
    .await
    .expect("thread_heads with live reply");
    assert_eq!(
        live_head.as_deref(),
        Some(live_reply_ev.id.as_bytes().as_slice())
    );

    sqlx::query("UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(live_reply_ev.id.as_bytes().as_slice())
        .execute(f.db.pool())
        .await
        .expect("soft-delete live reply");

    f.db.warm_activity(f.community)
        .await
        .expect("warm_activity after deleting live reply");
    let after_delete: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT activity_id FROM thread_heads WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&root_id)
    .fetch_one(f.db.pool())
    .await
    .expect("thread_heads after live reply delete");
    assert!(
        after_delete.is_none(),
        "thread repair must not fall back to an imported reply preview"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn search_backfill_outbox_below_bounds_import_queue() {
    let f = fixture().await;
    let bound = crate::search_backfill::effective_backfill_bound(2, 1, Some(2));
    assert_eq!(bound, 2);

    let ev1 = signed_msg(&f.relay_keys, f.channel_id, 1_650_000_000, "q1");
    let ev2 = signed_msg(&f.relay_keys, f.channel_id, 1_650_000_010, "q2");
    for (idx, ev) in [&ev1, &ev2].into_iter().enumerate() {
        sqlx::query(
            "INSERT INTO search_outbox (community_id, event_id, event_created_at) \
             VALUES ($1, $2, $3)",
        )
        .bind(f.community.as_uuid())
        .bind(ev.id.as_bytes().as_slice())
        .bind(DateTime::from_timestamp(ev.created_at.as_secs() as i64, 0).expect("ts"))
        .execute(f.db.pool())
        .await
        .expect("insert outbox row");
        if idx == 0 {
            // Other parallel tests may share the DB; assert at least that once
            // `bound` rows exist for this community, `outbox_below(bound)` is false.
            continue;
        }
    }
    assert!(
        !crate::search_backfill::outbox_below(f.db.pool(), bound)
            .await
            .expect("outbox_below at bound"),
        "outbox with >= bound active rows must fail the backfill bound check"
    );
}

/// Start a session for source channel `source` and skip its warm-up.
async fn warmed_session(f: &Fixture, channel_id: Uuid, source: &str) -> ChannelImportSession {
    let session =
        f.db.start_or_resume_channel_import_session(
            Scope::Channel(f.community, channel_id),
            &auth_for(&f.owner_key),
            StartImportSessionParams {
                channel_id,
                resume_job_id: None,
                source_namespace: "slack:T1".into(),
                source_channel_id: source.into(),
                source_channel_name: "general".into(),
                total_messages: 0,
                require_private_target: false,
            },
        )
        .await
        .expect("start session");
    sqlx::query(
        "UPDATE channel_import_jobs SET warm_until = NOW() - interval '1 second' \
         WHERE community_id = $1 AND channel_id = $2 AND id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(channel_id)
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("skip warm-up");
    session
}

async fn commit(
    f: &Fixture,
    session: &ChannelImportSession,
    seq: i64,
    items: Vec<PreparedImportItem>,
) -> BatchCommitOutcome {
    f.db.commit_channel_import_batch(
        Scope::Channel(f.community, session.channel_id),
        session.id,
        &auth_for(&f.owner_key),
        seq,
        [seq as u8; 32],
        PreparedImportBatch {
            items,
            media_publication_hashes: Vec::new(),
        },
    )
    .await
    .expect("commit batch")
}

/// What a batch at `seq` finds already imported for `ids`.
async fn already_imported(
    f: &Fixture,
    session: &ChannelImportSession,
    seq: i64,
    ids: &[&str],
) -> HashMap<String, MappedImportEvent> {
    let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    let outcome =
        f.db.preflight_channel_import_batch(
            Scope::Channel(f.community, session.channel_id),
            session.id,
            &auth_for(&f.owner_key),
            seq,
            [0xEE; 32],
        )
        .await
        .expect("preflight");
    let BatchPreflightOutcome::Ready { session } = outcome else {
        panic!("expected Ready, got {outcome:?}");
    };
    f.db.lookup_imported_channel_messages(
        Scope::Channel(f.community, session.channel_id),
        &session,
        &ids,
    )
    .await
    .expect("lookup")
}

async fn finish(f: &Fixture, session: &ChannelImportSession) {
    f.db.finish_channel_import_session(
        Scope::Channel(f.community, session.channel_id),
        session.id,
        &auth_for(&f.owner_key),
        ImportSessionStatus::Completed,
    )
    .await
    .expect("finish session");
}

/// A later session finds what an earlier one imported by source ID, live or
/// deleted, so a message that changed at the source is not written twice and
/// a deleted one does not come back. The match is exact: another source
/// channel, Buzz channel or ID, or an ID that only appears in another tag,
/// finds nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_later_session_finds_changed_and_deleted_messages_by_source_id() {
    let f = fixture().await;
    let ts = 1_700_000_000i64;
    let first = warmed_session(&f, f.channel_id, "C1").await;
    let root = signed_imported_msg(&f, &first, "root", ts, "root");
    let gone = signed_imported_msg(&f, &first, "gone", ts + 1, "deleted later");
    // "author-id" is this event's author, not its import ID.
    let decoy = EventBuilder::new(Kind::Custom(9), "decoy")
        .tags(
            signed_imported_msg(&f, &first, "decoy", ts + 2, "decoy")
                .tags
                .iter()
                .cloned()
                .chain([Tag::parse(["buzz:import-author", "author-id"]).expect("author tag")]),
        )
        .custom_created_at(Timestamp::from(ts as u64 + 2))
        .sign_with_keys(&f.relay_keys)
        .expect("sign decoy");
    let plain = |id: &str, event: Event| PreparedImportItem {
        source_message_id: id.into(),
        event,
        thread_meta: None,
    };
    let root_id = root.id.to_bytes();
    let gone_id = gone.id.to_bytes();
    let outcome = commit(
        &f,
        &first,
        1,
        vec![
            plain("root", root),
            plain("gone", gone),
            plain("decoy", decoy),
        ],
    )
    .await;
    assert!(matches!(
        outcome,
        BatchCommitOutcome::Committed {
            newly_inserted: 3,
            ..
        }
    ));
    finish(&f, &first).await;
    sqlx::query("UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(gone_id.as_slice())
        .execute(f.db.pool())
        .await
        .expect("soft-delete");

    let second = warmed_session(&f, f.channel_id, "C1").await;
    assert_ne!(second.id, first.id);
    let found = already_imported(&f, &second, 1, &["root", "gone", "new", "author-id"]).await;
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found["root"].event_id, root_id);
    assert!(found["root"].is_live);
    assert_eq!(found["gone"].event_id, gone_id);
    assert!(!found["gone"].is_live);

    // A new reply attaches to the parent the earlier session imported.
    let reply = signed_imported_msg(&f, &second, "new", ts + 10, "new reply");
    let reply_id = reply.id.to_bytes();
    let root_at = DateTime::from_timestamp(ts, 0);
    let outcome = commit(
        &f,
        &second,
        1,
        vec![PreparedImportItem {
            source_message_id: "new".into(),
            event: reply,
            thread_meta: Some(ImportedThreadMeta {
                parent_event_id: Some(root_id.to_vec()),
                parent_event_created_at: root_at,
                root_event_id: Some(root_id.to_vec()),
                root_event_created_at: root_at,
                depth: 1,
                broadcast: false,
            }),
        }],
    )
    .await;
    assert!(matches!(
        outcome,
        BatchCommitOutcome::Committed {
            newly_inserted: 1,
            ..
        }
    ));
    let found = already_imported(&f, &second, 2, &["new"]).await;
    assert_eq!(found["new"].event_id, reply_id);
    assert_eq!(found["new"].root_event_id, Some(root_id));
    assert_eq!(found["new"].depth, 1);
    assert!(found["new"].is_live);

    // Deleting the root makes the reply a dead parent too.
    sqlx::query("UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(root_id.as_slice())
        .execute(f.db.pool())
        .await
        .expect("soft-delete root");
    let found = already_imported(&f, &second, 2, &["new"]).await;
    assert!(!found["new"].is_live);
    finish(&f, &second).await;

    let other_source = warmed_session(&f, f.channel_id, "C2").await;
    assert!(already_imported(&f, &other_source, 1, &["root", "gone"])
        .await
        .is_empty());
    let other_channel = Uuid::new_v4();
    crate::channel::create_channel_with_id(
        f.db.pool(),
        f.community,
        other_channel,
        "other-channel",
        ChannelType::Stream,
        ChannelVisibility::Open,
        None,
        &f.owner_key,
        None,
        &[],
    )
    .await
    .expect("other channel");
    let elsewhere = warmed_session(&f, other_channel, "C1").await;
    assert!(already_imported(&f, &elsewhere, 1, &["root", "gone"])
        .await
        .is_empty());
}

/// A plain top-level item for `source_message_id`.
fn top_level(source_message_id: &str, event: Event) -> PreparedImportItem {
    PreparedImportItem {
        source_message_id: source_message_id.into(),
        event,
        thread_meta: None,
    }
}

/// The commit does not search for messages imported since the caller looked,
/// because its session and sequence checks refuse every batch whose lookup
/// could have missed one: another batch of the same session took the sequence
/// number, or the session closed and a later one imported the message.
///
/// Mutation: drop the sequence check from the commit, or its closed-session
/// check → the message is written twice → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_batch_whose_lookup_is_out_of_date_cannot_commit() {
    let f = fixture().await;
    let ts = 1_700_000_000i64;
    let first = warmed_session(&f, f.channel_id, "C1").await;
    assert!(already_imported(&f, &first, 1, &["m"]).await.is_empty());

    // Another writer in the session imports "m" as the same batch number.
    let event = signed_imported_msg(&f, &first, "m", ts, "first");
    let outcome = commit(&f, &first, 1, vec![top_level("m", event)]).await;
    assert!(matches!(outcome, BatchCommitOutcome::Committed { .. }));
    let edited = signed_imported_msg(&f, &first, "m", ts + 1, "edited");
    let outcome =
        f.db.commit_channel_import_batch(
            Scope::Channel(f.community, f.channel_id),
            first.id,
            &auth_for(&f.owner_key),
            1,
            [0xAB; 32],
            PreparedImportBatch {
                items: vec![top_level("m", edited)],
                media_publication_hashes: Vec::new(),
            },
        )
        .await
        .expect("commit with a stale lookup");
    assert!(matches!(
        outcome,
        BatchCommitOutcome::SequenceConflict { expected_seq: 2 }
    ));

    // The session closes, and a later one imports "n".
    assert!(already_imported(&f, &first, 2, &["n"]).await.is_empty());
    finish(&f, &first).await;
    let second = warmed_session(&f, f.channel_id, "C1").await;
    let event = signed_imported_msg(&f, &second, "n", ts + 2, "first");
    let outcome = commit(&f, &second, 1, vec![top_level("n", event)]).await;
    assert!(matches!(outcome, BatchCommitOutcome::Committed { .. }));
    let edited = signed_imported_msg(&f, &first, "n", ts + 3, "edited");
    let outcome = commit(&f, &first, 2, vec![top_level("n", edited)]).await;
    assert!(matches!(outcome, BatchCommitOutcome::SessionClosed { .. }));

    let written: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND kind = 9")
            .bind(f.community.as_uuid())
            .fetch_one(f.db.pool())
            .await
            .expect("count");
    assert_eq!(written, 2);
}

/// The lookup waits for no lock a join, removal or topic edit holds, and
/// holds none they need.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_lookup_does_not_wait_for_the_channel_lock() {
    let f = fixture().await;
    let session = warmed_session(&f, f.channel_id, "C1").await;
    let mut held = f.db.pool().begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM channels WHERE community_id = $1 AND id = $2 FOR UPDATE")
        .bind(f.community.as_uuid())
        .bind(f.channel_id)
        .execute(&mut *held)
        .await
        .expect("lock channel");
    let found = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        already_imported(&f, &session, 1, &["m"]),
    )
    .await
    .expect("lookup must not wait for the channel row");
    assert!(found.is_empty());
    held.rollback().await.expect("rollback");
}

/// `signed_imported_msg`, attributed to `actor` as an operator's user mapping
/// does.
fn attributed_msg(
    f: &Fixture,
    session: &ChannelImportSession,
    source_message_id: &str,
    created_at: i64,
    actor: &Keys,
    thread: Option<(&Event, &Event)>,
) -> Event {
    let plain = signed_imported_msg(f, session, source_message_id, created_at, "private words");
    let author = actor.public_key().to_hex();
    EventBuilder::new(plain.kind, plain.content.clone())
        .tags(plain.tags.iter().cloned())
        .tags([
            Tag::parse(["actor", author.as_str()]).expect("actor tag"),
            Tag::parse(["buzz:import-author", "Alice"]).expect("author tag"),
        ])
        .tags(reply_tags(thread))
        .custom_created_at(plain.created_at)
        .sign_with_keys(&f.relay_keys)
        .expect("sign attributed message")
}

/// The tags of a reply in `thread` (its root and its parent), as the relay
/// writes them: a direct reply names only its parent.
fn reply_tags(thread: Option<(&Event, &Event)>) -> Vec<Tag> {
    let mut tags = Vec::new();
    if let Some((root, parent)) = thread {
        if root.id != parent.id {
            tags.push(Tag::parse(["e", &root.id.to_hex(), "", "root"]).expect("root tag"));
        }
        tags.push(Tag::parse(["e", &parent.id.to_hex(), "", "reply"]).expect("reply tag"));
    }
    tags
}

fn created(event: &Event) -> DateTime<Utc> {
    DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("timestamp")
}

/// `event` as a reply in `thread` (its root and its parent) at `depth`.
fn reply_to(
    source_message_id: &str,
    event: Event,
    (root, parent): (&Event, &Event),
    depth: i32,
) -> PreparedImportItem {
    PreparedImportItem {
        source_message_id: source_message_id.into(),
        event,
        thread_meta: Some(ImportedThreadMeta {
            parent_event_id: Some(parent.id.to_bytes().to_vec()),
            parent_event_created_at: Some(created(parent)),
            root_event_id: Some(root.id.to_bytes().to_vec()),
            root_event_created_at: Some(created(root)),
            depth,
            broadcast: false,
        }),
    }
}

/// Account cleanup erases imported messages without forgetting that they were
/// imported: each stays as an empty row that a later import finds, so none
/// comes back, and a new reply under one has no live parent. An erased reply
/// that no surviving reply needs leaves its thread, so thread reads skip it. One
/// with a surviving reply below it, with or without thread metadata, keeps its
/// place and so do its ancestors. Import tags on an event the relay did not sign
/// are not kept.
///
/// Mutation: drop the imported IDs from `retention::needed`, the import tags
/// from the erasing update, the `removed` or `$5` conditions or the recursive
/// step from `detach.sql` → RED.
async fn account_cleanup_keeps_erased_imports(batch_size: u16) {
    let f = fixture().await;
    let ts = 1_700_000_000i64;
    let (alice, bob) = (Keys::generate(), Keys::generate());
    for keys in [&alice, &bob] {
        f.db.ensure_user(Scope::Home(f.community), keys.public_key().as_bytes())
            .await
            .expect("user");
    }
    let first = warmed_session(&f, f.channel_id, "C1").await;
    let erased = |id: &str, at: i64, thread: Option<(&Event, &Event)>| {
        attributed_msg(&f, &first, id, ts + at, &alice, thread)
    };
    let other = |id: &str, at: i64| signed_imported_msg(&f, &first, id, ts + at, "someone else");
    let root = erased("root", 0, None);
    let parent = other("parent", 1);
    let direct = Some((&parent, &parent));
    // Nobody else replied under these.
    let leaf = erased("leaf", 2, direct);
    let deep = erased("deep", 3, Some((&parent, &leaf)));
    let answered = erased("answered", 4, direct);
    // Someone else replied under these: "cited" by a marked reply without
    // thread metadata, "outer" only through "inner".
    let middle = erased("middle", 5, direct);
    let cited = erased("cited", 6, direct);
    let outer = erased("outer", 7, direct);
    let inner = erased("inner", 8, Some((&parent, &outer)));
    let on_parent = (&parent, &parent);
    let outcome = commit(
        &f,
        &first,
        1,
        vec![
            top_level("root", root.clone()),
            reply_to("kept-reply", other("kept-reply", 9), (&root, &root), 1),
            top_level("parent", parent.clone()),
            reply_to("leaf", leaf.clone(), on_parent, 1),
            reply_to("deep", deep.clone(), (&parent, &leaf), 2),
            reply_to("answered", answered.clone(), on_parent, 1),
            reply_to("middle", middle.clone(), on_parent, 1),
            reply_to(
                "under-middle",
                other("under-middle", 10),
                (&parent, &middle),
                2,
            ),
            reply_to("cited", cited.clone(), on_parent, 1),
            reply_to("outer", outer.clone(), on_parent, 1),
            reply_to("inner", inner.clone(), (&parent, &outer), 2),
            reply_to(
                "under-inner",
                other("under-inner", 11),
                (&parent, &inner),
                3,
            ),
        ],
    )
    .await;
    assert!(matches!(
        outcome,
        BatchCommitOutcome::Committed {
            newly_inserted: 12,
            ..
        }
    ));
    finish(&f, &first).await;

    let scope = Scope::Channel(f.community, f.channel_id);
    let native = |author: &Keys, under: &Event| {
        EventBuilder::new(Kind::Custom(9), "ordinary reply")
            .tags([Tag::parse(["h", &f.channel_id.to_string()]).expect("h tag")])
            .tags(reply_tags(Some((&parent, under))))
            .custom_created_at(Timestamp::now())
            .sign_with_keys(author)
            .expect("sign")
    };
    // Alice's ordinary reply to her imported one is deleted with it.
    let own_reply = native(&alice, &answered);
    f.db.insert_event_with_thread_metadata(
        scope.clone(),
        &own_reply,
        Some(crate::event::ThreadMetadataParams {
            event_id: own_reply.id.as_bytes(),
            event_created_at: created(&own_reply),
            channel_id: f.channel_id,
            parent_event_id: Some(answered.id.as_bytes()),
            parent_event_created_at: Some(created(&answered)),
            root_event_id: Some(parent.id.as_bytes()),
            root_event_created_at: Some(created(&parent)),
            depth: 2,
            broadcast: false,
        }),
    )
    .await
    .expect("insert own reply");
    f.db.insert_event(scope.clone(), &native(&bob, &cited))
        .await
        .expect("insert marked reply");
    // Alice's own message with copied import tags is an ordinary message.
    let forged = EventBuilder::new(Kind::Custom(9), "mine")
        .tags(signed_imported_msg(&f, &first, "forged", ts, "").tags)
        .custom_created_at(Timestamp::now())
        .sign_with_keys(&alice)
        .expect("sign");
    f.db.insert_event(scope, &forged).await.expect("insert");
    // The case that used to resurrect the leaf as a top-level post.
    sqlx::query("UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(parent.id.as_bytes().as_slice())
        .execute(f.db.pool())
        .await
        .expect("soft-delete parent");

    let options = crate::user_deletion::content_batches::ContentBatchOptions {
        community: *f.community.as_uuid(),
        pubkey: alice.public_key().to_hex(),
        relay_pubkey: Some(f.relay_keys.public_key().to_hex()),
        batch_size,
        max_items: 1000,
    };
    let clean = || async {
        f.db.user_deletion_store()
            .run_message_batches(
                &options,
                crate::user_deletion::ExecutionMode::Delete,
                None,
                &mut Vec::new(),
            )
            .await
            .expect("account cleanup")
    };
    let summary = clean().await;
    assert_eq!((summary.items, summary.scrubbed_events), (10, 8));
    assert_eq!(clean().await.items, 0, "a rerun finds nothing left");

    let deleted_left: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE id = ANY($1)")
        .bind(vec![
            forged.id.as_bytes().to_vec(),
            own_reply.id.as_bytes().to_vec(),
        ])
        .fetch_one(f.db.pool())
        .await
        .expect("count");
    assert_eq!(deleted_left, 0);
    for (id, event, kept_thread, in_thread) in [
        ("root", &root, None, true),
        ("leaf", &leaf, None, false),
        ("deep", &deep, None, false),
        ("answered", &answered, None, false),
        ("middle", &middle, direct, true),
        ("cited", &cited, direct, true),
        ("outer", &outer, direct, true),
        ("inner", &inner, Some((&parent, &outer)), true),
    ] {
        let (pubkey, content, sig, tags, deleted): (
            Vec<u8>,
            String,
            Vec<u8>,
            serde_json::Value,
            bool,
        ) = sqlx::query_as(
            "SELECT pubkey, content, sig, tags, deleted_at IS NOT NULL FROM events \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(f.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(f.db.pool())
        .await
        .expect("tombstone");
        assert!(pubkey.is_empty() && content.is_empty() && sig.is_empty() && deleted);
        let mut expected: Vec<serde_json::Value> = reply_tags(kept_thread)
            .iter()
            .map(|tag| serde_json::json!(tag.as_slice()))
            .collect();
        expected.push(serde_json::json!([
            IMPORT_CHANNEL_TAG,
            first.source_channel_discriminator()
        ]));
        expected.push(serde_json::json!([IMPORT_ID_TAG, id]));
        assert_eq!(tags, serde_json::Value::Array(expected), "{id}");
        let threaded: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM thread_metadata \
             WHERE community_id = $1 AND event_id = $2)",
        )
        .bind(f.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(f.db.pool())
        .await
        .expect("thread metadata");
        assert_eq!(threaded, in_thread, "{id}");
    }

    let second = warmed_session(&f, f.channel_id, "C1").await;
    let ids = [
        "root", "leaf", "deep", "answered", "middle", "cited", "outer", "inner", "new",
    ];
    let found = already_imported(&f, &second, 1, &ids).await;
    assert_eq!(found.len(), 8, "{found:?}");
    assert!(found.values().all(|event| !event.is_live), "{found:?}");

    // A reply imported later still finds its erased parent, and cannot join it.
    let reply = signed_imported_msg(&f, &second, "new", ts + 9, "new reply");
    let under_erased = reply_to("new", reply.clone(), (&root, &root), 1);
    assert!(matches!(
        commit(&f, &second, 1, vec![under_erased]).await,
        BatchCommitOutcome::ParentStale
    ));
    let outcome = commit(&f, &second, 1, vec![top_level("new", reply)]).await;
    assert!(matches!(
        outcome,
        BatchCommitOutcome::Committed {
            newly_inserted: 1,
            ..
        }
    ));
    let found = already_imported(&f, &second, 2, &["root", "leaf", "new"]).await;
    assert_eq!(found["new"].depth, 0);
    assert!(found["new"].is_live && !found["root"].is_live && !found["leaf"].is_live);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_cleanup_keeps_erased_imports_in_one_batch() {
    account_cleanup_keeps_erased_imports(100).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_cleanup_keeps_erased_imports_one_row_at_a_time() {
    account_cleanup_keeps_erased_imports(1).await;
}
