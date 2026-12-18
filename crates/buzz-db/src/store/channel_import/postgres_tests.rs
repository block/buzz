//! PostgreSQL regression tests for channel import sessions, replica writer
//! pinning, renewal grace continuity, transactional moderation, TTL rejection,
//! duplicate source-ID protection, and live reply-parent validation.

use super::*;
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
        db: Db::from_pool(pool),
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

async fn is_pinned(db: &Db, community: CommunityId, channel_id: Uuid) -> bool {
    let mut conn = db.pool().acquire().await.expect("acquire");
    is_channel_writer_pinned_on(&mut conn, community, Some(channel_id))
        .await
        .expect("pin check")
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn session_lifecycle_warmup_nested_threads_retry_and_post_commit_pin() {
    let f = fixture().await;
    let auth = auth_for(&f.owner_key);
    let scope = Scope::Community(f.community);

    assert!(!is_pinned(&f.db, f.community, f.channel_id).await);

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
    assert!(is_pinned(&f.db, f.community, f.channel_id).await);

    // Concurrent second start on the same active channel must fail via unique index.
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
    .expect_err("concurrent active session on same channel must fail");

    // Batch 1 before warm_until elapsed returns WarmingUp (425 Too Early).
    let early =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            1,
            [1u8; 32],
            &[],
            |_, _| unreachable!("prepare_items must not run during warmup"),
        )
        .await
        .expect("warmup check");
    assert!(matches!(early, BatchCommitOutcome::WarmingUp { .. }));

    // Fast-forward warm_until into the past.
    sqlx::query(
        "UPDATE channel_import_jobs SET warm_until = NOW() - interval '1 second' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("fast-forward warmup");

    // Commit batch 1 with root + depth-1 reply + media publication hash.
    let root_ts = 1_700_000_100i64;
    let reply1_ts = 1_700_000_200i64;
    let root_ev = signed_msg(&f.relay_keys, f.channel_id, root_ts, "root");
    let reply1_ev = signed_msg(&f.relay_keys, f.channel_id, reply1_ts, "reply 1");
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
            &[],
            |_, _| {
                Ok(PreparedImportBatch {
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
                })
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
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            1,
            [1u8; 32],
            &[],
            |_, _| unreachable!("duplicate retry must not invoke prepare_items"),
        )
        .await
        .expect("duplicate ack");
    assert!(matches!(dup, BatchCommitOutcome::DuplicateAck { .. }));

    let conflict =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            3,
            [3u8; 32],
            &[],
            |_, _| unreachable!(),
        )
        .await
        .expect("conflict");
    assert!(matches!(
        conflict,
        BatchCommitOutcome::SequenceConflict { expected_seq: 2 }
    ));

    // Batch 2 replies to m2 (which is itself a reply to m1) -> verifies native ancestry resolution.
    let reply2_ts = 1_700_000_300i64;
    let reply2_ev = signed_msg(&f.relay_keys, f.channel_id, reply2_ts, "nested reply 2");
    let b2 =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            2,
            [2u8; 32],
            &["m2".into()],
            |_, parent_map| {
                let p = parent_map.get("m2").expect("m2 mapped");
                assert_eq!(p.event_id.as_slice(), reply1_id.as_slice());
                assert_eq!(
                    p.root_event_id.as_ref().map(|id| id.as_slice()),
                    Some(root_id.as_slice())
                );
                assert_eq!(p.depth, 1);
                Ok(PreparedImportBatch {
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
                })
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

    let root_descendants: i32 = sqlx::query_scalar(
        "SELECT descendant_count FROM thread_metadata WHERE community_id = $1 AND event_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&root_id)
    .fetch_one(f.db.pool())
    .await
    .expect("root descendants");
    assert_eq!(root_descendants, 2);

    // Finish session and confirm post-commit pin holds then releases after expiry.
    let done = f
        .db
        .finish_channel_import_session(scope, session.id, &auth, ImportSessionStatus::Completed)
        .await
        .expect("complete");
    assert_eq!(done.status, ImportSessionStatus::Completed);
    assert!(is_pinned(&f.db, f.community, f.channel_id).await);

    sqlx::query(
        "UPDATE channel_import_jobs SET writer_pinned_until = NOW() - interval '1 second' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("expire post-commit pin");
    assert!(!is_pinned(&f.db, f.community, f.channel_id).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn renewal_grace_pin_and_source_binding_and_near_expiry_rewarm() {
    let f = fixture().await;
    let auth = auth_for(&f.owner_key);
    let scope = Scope::Community(f.community);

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

    // Put session inside the commit margin (2s left) -> writer refuses, reader stays pinned.
    sqlx::query(
        "UPDATE channel_import_jobs \
         SET warm_until = NOW() - interval '10 seconds', \
             session_expires_at = NOW() + interval '2 seconds' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("move near expiry");

    let expired =
        f.db.commit_channel_import_batch(
            scope.clone(),
            session.id,
            &auth,
            1,
            [9u8; 32],
            &[],
            |_, _| unreachable!(),
        )
        .await
        .expect("commit near expiry");
    assert!(matches!(expired, BatchCommitOutcome::SessionExpired));
    assert!(is_pinned(&f.db, f.community, f.channel_id).await);

    // Even 30s AFTER session_expires_at elapsed, reader grace pin (75s) stays true.
    sqlx::query(
        "UPDATE channel_import_jobs \
         SET session_expires_at = NOW() - interval '30 seconds' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("move into grace window");
    assert!(is_pinned(&f.db, f.community, f.channel_id).await);

    // Resuming with a different source_channel_id must fail.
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
async fn duplicate_source_id_across_batches_and_deleted_parent_rejected() {
    let f = fixture().await;
    let auth = auth_for(&f.owner_key);
    let scope = Scope::Community(f.community);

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
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(session.id)
    .execute(f.db.pool())
    .await
    .expect("warmup");

    let root_ts = 1_700_000_500i64;
    let root_ev = signed_msg(&f.relay_keys, f.channel_id, root_ts, "orig");
    let root_id = root_ev.id.as_bytes().to_vec();
    f.db.commit_channel_import_batch(
        scope.clone(),
        session.id,
        &auth,
        1,
        [1u8; 32],
        &[],
        |_, _| {
            Ok(PreparedImportBatch {
                items: vec![PreparedImportItem {
                    source_message_id: "dup-id".into(),
                    event: root_ev,
                    thread_meta: None,
                }],
                media_publication_hashes: Vec::new(),
            })
        },
    )
    .await
    .expect("batch 1");

    // Batch 2 reusing source_message_id "dup-id" with different content must abort atomically.
    let dup_ev = signed_msg(&f.relay_keys, f.channel_id, root_ts + 1, "changed");
    f.db.commit_channel_import_batch(
        scope.clone(),
        session.id,
        &auth,
        2,
        [2u8; 32],
        &[],
        |_, _| {
            Ok(PreparedImportBatch {
                items: vec![PreparedImportItem {
                    source_message_id: "dup-id".into(),
                    event: dup_ev,
                    thread_meta: None,
                }],
                media_publication_hashes: Vec::new(),
            })
        },
    )
    .await
    .expect_err("duplicate source_message_id across batches must fail");

    // Soft-delete root event; attaching thread_meta to the tombstone is still rejected,
    // while parent_map reports `is_live == false` so callers degrade orphaned replies
    // to top-level roots instead of permanently stalling the session.
    sqlx::query("UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(&root_id)
        .execute(f.db.pool())
        .await
        .expect("soft-delete root");

    let reply_ev = signed_msg(&f.relay_keys, f.channel_id, root_ts + 2, "reply to deleted");
    f.db.commit_channel_import_batch(
        scope.clone(),
        session.id,
        &auth,
        2,
        [3u8; 32],
        &["dup-id".into()],
        |_, parent_map| {
            let p = parent_map.get("dup-id").expect("mapped");
            assert!(
                !p.is_live,
                "soft-deleted parent must report is_live = false"
            );
            Ok(PreparedImportBatch {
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
            })
        },
    )
    .await
    .expect_err("reply attaching thread_meta to soft-deleted parent must fail");

    // Degrading the orphaned reply to a root (thread_meta: None) succeeds and advances seq.
    let degraded_ev = signed_msg(&f.relay_keys, f.channel_id, root_ts + 2, "orphan degraded");
    let degraded =
        f.db.commit_channel_import_batch(
            scope,
            session.id,
            &auth,
            2,
            [4u8; 32],
            &["dup-id".into()],
            |_, parent_map| {
                let p = parent_map.get("dup-id").expect("mapped");
                assert!(!p.is_live);
                Ok(PreparedImportBatch {
                    items: vec![PreparedImportItem {
                        source_message_id: "reply-1".into(),
                        event: degraded_ev,
                        thread_meta: None,
                    }],
                    media_publication_hashes: Vec::new(),
                })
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
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ttl_channels_moderation_and_private_channel_probing_are_blocked() {
    let f = fixture().await;
    let scope = Scope::Community(f.community);

    // Non-member receives uniform AccessDenied for both existing private channel and unknown UUID.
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
    let err_missing =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &outsider_auth,
            StartImportSessionParams {
                channel_id: Uuid::new_v4(),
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

    // TTL channel is rejected to avoid lock-order inversion with live TTL refresh.
    sqlx::query(
        "UPDATE channels SET ttl_seconds = 3600, ttl_deadline = NOW() + interval '1 hour' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .execute(f.db.pool())
    .await
    .expect("enable ttl");
    let owner_auth = auth_for(&f.owner_key);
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

    // Clear TTL, then ban the owner and verify transactional moderation refuses import.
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
    let ban_err =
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
        .expect_err("banned owner must be refused transactionally");
    assert!(matches!(
        ban_err,
        DbError::ChannelImportRestricted {
            banned: true,
            own_banned: true
        }
    ));

    // Even an allowlisted operator override must NOT bypass transactional moderation.
    let banned_operator_auth = ChannelImportAuth {
        requester_pubkey: &f.owner_key,
        allow_operator_override: true,
        nip_fi: None,
        nip_fi_modes: &[],
    };
    let op_ban_err =
        f.db.start_or_resume_channel_import_session(
            scope.clone(),
            &banned_operator_auth,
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
        .expect_err("banned operator must still be refused transactionally");
    assert!(matches!(
        op_ban_err,
        DbError::ChannelImportRestricted {
            banned: true,
            own_banned: true
        }
    ));

    // Unban owner, verify require_private_target rejects an open channel AND
    // rejects a private channel transitioned to open during warm-up.
    sqlx::query("DELETE FROM community_bans WHERE community_id = $1 AND pubkey = $2")
        .bind(f.community.as_uuid())
        .bind(f.owner_key.as_slice())
        .execute(f.db.pool())
        .await
        .expect("unban");
    let open_err =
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
        .expect_err("require_private_target must reject open channel");
    assert!(matches!(open_err, DbError::AccessDenied(_)));

    // Switch channel to private, start session with require_private_target=true,
    // then flip visibility to open during warm-up and confirm batch commit fails.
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
    sqlx::query(
        "UPDATE channel_import_jobs SET warm_until = NOW() - interval '1 second' \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(priv_session.id)
    .execute(f.db.pool())
    .await
    .expect("warmup");
    sqlx::query("UPDATE channels SET visibility = 'open' WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(f.channel_id)
        .execute(f.db.pool())
        .await
        .expect("flip open during warmup");
    let race_err =
        f.db.commit_channel_import_batch(
            scope.clone(),
            priv_session.id,
            &owner_auth,
            1,
            [5u8; 32],
            &[],
            |_, _| unreachable!(),
        )
        .await
        .expect_err("visibility flip to open during warmup must block private import batch");
    assert!(matches!(race_err, DbError::AccessDenied(_)));

    // Unlisted open channels must NOT be discoverable by non-members on GET list/detail.
    sqlx::query(
        "UPDATE channels SET visibility = 'open', unlisted = true WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .execute(f.db.pool())
    .await
    .expect("mark unlisted");
    assert!(f
        .db
        .get_channel_import_session_for_reader(scope.clone(), priv_session.id, &outsider)
        .await
        .expect("outsider get unlisted")
        .is_none());
    assert!(f
        .db
        .list_channel_import_sessions_for_reader(scope.clone(), &outsider)
        .await
        .expect("outsider list unlisted")
        .is_empty());
    assert!(f
        .db
        .get_channel_import_session_for_reader(scope.clone(), priv_session.id, &f.owner_key)
        .await
        .expect("owner get unlisted")
        .is_some());

    // Removed private-channel member immediately loses visibility on fresh GET queries.
    sqlx::query(
        "UPDATE channels SET visibility = 'private', unlisted = false WHERE community_id = $1 AND id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .execute(f.db.pool())
    .await
    .expect("mark private");
    let member = Keys::generate().public_key().to_bytes();
    crate::user::ensure_user(f.db.pool(), f.community, &member)
        .await
        .expect("member user");
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
         VALUES ($1, $2, $3, 'member')",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(member.as_slice())
    .execute(f.db.pool())
    .await
    .expect("add member");
    assert!(f
        .db
        .get_channel_import_session_for_reader(scope.clone(), priv_session.id, &member)
        .await
        .expect("active member sees session")
        .is_some());
    sqlx::query(
        "UPDATE channel_members SET removed_at = NOW() \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel_id)
    .bind(member.as_slice())
    .execute(f.db.pool())
    .await
    .expect("remove member");
    assert!(f
        .db
        .get_channel_import_session_for_reader(scope.clone(), priv_session.id, &member)
        .await
        .expect("removed member denied get")
        .is_none());
    assert!(f
        .db
        .list_channel_import_sessions_for_reader(scope, &member)
        .await
        .expect("removed member denied list")
        .is_empty());
}
