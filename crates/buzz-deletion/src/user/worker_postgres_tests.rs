use super::*;
use buzz_db::Db;

#[path = "worker_postgres_tests/agent_owners.rs"]
mod agent_owners_postgres_tests;
#[path = "worker_postgres_tests/fixture.rs"]
mod media_fixture;
#[path = "worker_postgres_tests/media_retry.rs"]
mod media_retry_postgres_tests;
#[path = "worker_postgres_tests/owned_review.rs"]
mod owned_review_postgres_tests;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn deletion_visits_only_memberships_saved_at_submission() {
    let fixture = media_fixture::fixture().await;
    let users = Db::from_pool(fixture.pool.clone()).user_deletion_store();
    let subject = nostr::Keys::generate().public_key().to_hex();
    let current = Uuid::from_u128(11);
    let former = Uuid::from_u128(12);
    for community in [current, former] {
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')",
        )
        .bind(community)
        .bind(&subject)
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig)
            VALUES ($1,decode(repeat('aa',32),'hex'),decode($2,'hex'),now(),9,'[]','hello',decode(repeat('00',64),'hex'))")
            .bind(community).bind(&subject).execute(&fixture.pool).await.unwrap();
    }
    sqlx::query("DELETE FROM relay_members WHERE community_id=$1 AND pubkey=$2")
        .bind(former)
        .bind(&subject)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let preview = users.generate_inventory(&subject).await.unwrap();
    let listed = preview["communities"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["community_id"], current.to_string());

    let read_only = users
        .submit_for_mode(&subject, "reader", None, true)
        .await
        .unwrap();
    let deletion = users.submit(&subject, "operator", None).await.unwrap();
    let error = run(
        &fixture.store,
        deletion.id,
        "worker",
        &fixture.options(),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("unapproved"));
    assert!(fixture
        .store
        .inspect(deletion.id)
        .await
        .unwrap()
        .stage_history
        .is_empty());
    for request in [&read_only, &deletion] {
        assert_eq!(request.inventory_manifest.as_ref(), Some(&preview));
        users
            .approve(
                request.id,
                "reviewer",
                request.inventory_digest.as_deref().unwrap(),
            )
            .await
            .unwrap();
    }
    // Losing the remaining membership after approval must not change the saved list.
    sqlx::query("DELETE FROM relay_members WHERE community_id=$1 AND pubkey=$2")
        .bind(current)
        .bind(&subject)
        .execute(&fixture.pool)
        .await
        .unwrap();
    for (id, delete) in [(read_only.id, false), (deletion.id, true)] {
        let options = RunOptions {
            delete,
            ..fixture.options()
        };
        run(
            &fixture.store,
            id,
            "worker",
            &options,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let result = fixture.store.inspect(id).await.unwrap();
        assert_eq!(result.request.status, "completed");
        assert!(result
            .stage_history
            .iter()
            .any(|row| row.target_community_id == Some(current)));
        assert!(result
            .stage_history
            .iter()
            .all(|row| row.target_community_id != Some(former)));
        let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT community_id FROM events WHERE pubkey=decode($1,'hex') AND content='hello' ORDER BY community_id")
            .bind(&subject).fetch_all(&fixture.pool).await.unwrap();
        assert_eq!(
            remaining,
            if delete {
                vec![former]
            } else {
                vec![current, former]
            }
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn executor_completes_two_communities_and_completed_rerun_is_read_only() {
    let f = media_fixture::fixture().await;
    let store = &f.store;
    let id = f.id;
    sqlx::query("DELETE FROM relay_members WHERE pubkey = $1")
        .bind(store.get(id).await.unwrap().target)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(15),
            run(store, id, "worker", &f.options(), &CancellationToken::new())
        )
        .await
        .unwrap()
        .unwrap(),
        0
    );
    assert_eq!(store.get(id).await.unwrap().status, "completed");
    let before = serde_json::to_value(store.inspect(id).await.unwrap()).unwrap();
    assert_eq!(
        run(store, id, "worker", &f.options(), &CancellationToken::new())
            .await
            .unwrap(),
        0
    );
    let users = Db::from_pool(f.pool.clone()).user_deletion_store();
    let fresh = users
        .submit(&store.get(id).await.unwrap().target, "submitter", None)
        .await
        .unwrap();
    assert_ne!(fresh.id, id);
    assert_ne!(
        fresh.inventory_digest,
        store.get(id).await.unwrap().inventory_digest
    );
    let fresh_state = store.inspect(fresh.id).await.unwrap();
    assert!(fresh_state.approvals.is_empty());
    assert!(fresh_state.stage_history.is_empty());
    users
        .approve(
            fresh.id,
            "approver",
            fresh.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        run(
            store,
            fresh.id,
            "worker",
            &f.options(),
            &CancellationToken::new()
        )
        .await
        .unwrap(),
        0
    );
    assert_eq!(store.get(fresh.id).await.unwrap().status, "completed");
    assert_eq!(
        serde_json::to_value(store.inspect(id).await.unwrap()).unwrap(),
        before
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn next_step_advances_one_handler_at_a_time_through_completion() {
    let f = media_fixture::fixture().await;
    let store = &f.store;
    let id = f.id;
    sqlx::query("DELETE FROM relay_members WHERE pubkey = $1")
        .bind(store.get(id).await.unwrap().target)
        .execute(&f.pool)
        .await
        .unwrap();
    let one = RunOptions {
        next_step: true,
        ..f.options()
    };
    let paused = store.inspect(id).await.unwrap();
    assert_eq!(paused.request.status, "running");
    assert!(paused.execution.lease_owner.is_none());
    assert_eq!(paused.stage_history.len(), 2);
    assert_eq!(paused.stage_history[1].stage, "wait_for_draining");
    assert_eq!(paused.stage_history[1].status, "pending");
    let gate = serde_json::to_value(&paused.stage_history[0]).unwrap();
    for completed_handlers in 2..=12 {
        run(store, id, "worker-b", &one, &CancellationToken::new())
            .await
            .unwrap();
        let after = store.inspect(id).await.unwrap();
        assert!(after.execution.lease_owner.is_none());
        assert_eq!(
            after
                .stage_history
                .iter()
                .filter(|s| s.status == "completed")
                .count(),
            completed_handlers
        );
        if completed_handlers < 12 {
            assert_eq!(after.stage_history.len(), completed_handlers + 1);
            let current = after.stage_history.iter().find(|s| s.is_current).unwrap();
            assert_eq!(current.status, "pending");
            assert!(current.started_at.is_none());
            // The step that makes account deletion current saves its warning,
            // before the operator's next step can confirm cleanup.
            assert_eq!(
                current.metadata_json.get("warning").is_some(),
                current.stage == "delete_account",
                "{}",
                current.stage
            );
        } else {
            assert_eq!(after.stage_history.len(), 12);
            assert!(!after.stage_history.iter().any(|s| s.is_current));
        }
    }
    assert_eq!(store.get(id).await.unwrap().status, "completed");
    let done = store.inspect(id).await.unwrap();
    assert_eq!(serde_json::to_value(&done.stage_history[0]).unwrap(), gate);
    crate::user::delete_account::assert_saved_warning(&done.stage_history);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn read_only_run_writes_selected_keys_and_preserves_source_rows() {
    let f = media_fixture::fixture_with_roles(&["member", "member", "owner"]).await;
    let ordinary = f.store.get(f.id).await.unwrap();
    let db = Db::from_pool(f.pool.clone());
    let preview = db
        .user_deletion_store()
        .create_preview(ordinary.id)
        .await
        .unwrap();
    assert_ne!(preview.id, ordinary.id);
    assert_eq!(preview.inventory_manifest, ordinary.inventory_manifest);
    let path = std::env::temp_dir().join(format!("buzz-rows-{}.ndjson", Uuid::new_v4()));
    let mut options = f.options();
    options.delete = false;
    options.identity = None;
    options.row_ids = Some(path.clone());
    options.next_step = true;
    run(
        &f.store,
        preview.id,
        "reader",
        &options,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(f.store.get(preview.id).await.unwrap().status, "running");
    options.next_step = false;
    run(
        &f.store,
        preview.id,
        "reader",
        &options,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let done = f.store.inspect(preview.id).await.unwrap();
    assert_eq!(done.request.status, "completed");
    assert!(done.approvals.is_empty());
    assert_eq!(
        done.stage_history.last().unwrap().stage,
        "wait_for_completion"
    );
    for name in ["gate_user", "delete_account"] {
        let skipped = done
            .stage_history
            .iter()
            .find(|row| row.stage == name)
            .unwrap();
        assert_eq!(skipped.metadata_json["result"]["skipped"], true);
    }
    let rows = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let rows: Vec<serde_json::Value> = rows
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(rows
        .iter()
        .all(|r| r["request_id"] == preview.id.to_string() && r["mode"] == "read-only"));
    assert!(rows.iter().any(|r| r["stage"] == "purge_media"
        && r["file_hash"] == "a".repeat(64)
        && r["action"] == "delete"));
    assert!(rows
        .iter()
        .filter(|r| r["stage"] == "purge_media")
        .all(|r| r.get("version").is_none()));
    assert_eq!(f.requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(rows.iter().any(|r| r["stage"] == "purge_account"
        && r["table"] == "relay_members"
        && r["key"]["pubkey"] == ordinary.target));
    let accounts: Vec<_> = done
        .stage_history
        .iter()
        .filter(|s| s.stage == "purge_account")
        .collect();
    assert_eq!(accounts.len(), 2);
    let owner = Uuid::from_u128(13);
    let stage = done
        .stage_history
        .iter()
        .find(|s| s.stage == "delete_owned_community")
        .unwrap();
    assert_eq!(
        stage.metadata_json["result"],
        serde_json::json!({"community_id":owner, "action":"would_submit"})
    );
    let proposals: Vec<_> = rows
        .iter()
        .filter(|r| r["stage"] == "delete_owned_community")
        .collect();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0]["community"], owner.to_string());
    assert_eq!(proposals[0]["action"], "would_submit");
    assert!(proposals[0].get("child_request_id").is_none());
    let children: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM community_deletion_requests WHERE community_id = $1",
    )
    .bind(owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(children, 0);
    assert!(accounts
        .iter()
        .all(|s| s.metadata_json["result"]["items"].as_u64().unwrap() > 0));
    assert_eq!(f.uploader_count().await, 1);
    assert!(!f.deleted.load(std::sync::atomic::Ordering::SeqCst));
    options.delete = true;
    assert!(run(
        &f.store,
        preview.id,
        "reader",
        &options,
        &CancellationToken::new()
    )
    .await
    .is_err());
}

async fn mark_community(pool: &sqlx::PgPool, id: Uuid, state: &str) {
    sqlx::query("UPDATE communities SET deletion_state=$2, deleted_at=CASE WHEN $2='tombstone' THEN now() END WHERE id=$1")
        .bind(id).bind(state).execute(pool).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn participant_cleanup_resumes_after_an_independently_deleted_community() {
    let f = media_fixture::fixture().await;
    let a = Uuid::from_u128(11);
    let b = Uuid::from_u128(12);
    let options = f.options();
    let target = f.store.get(f.id).await.unwrap().target;
    sqlx::query("DELETE FROM relay_members WHERE pubkey=$1")
        .bind(&target)
        .execute(&f.pool)
        .await
        .unwrap();
    mark_community(&f.pool, a, "quiescing").await;
    let shutdown = CancellationToken::new();
    assert_eq!(
        run(&f.store, f.id, "first", &options, &shutdown)
            .await
            .unwrap(),
        3
    );
    mark_community(&f.pool, a, "tombstone").await;
    assert_eq!(
        run(&f.store, f.id, "resume", &options, &shutdown)
            .await
            .unwrap(),
        0
    );
    let saved = f.store.inspect(f.id).await.unwrap();
    assert_eq!(saved.request.status, "completed");
    assert!(saved
        .stage_history
        .iter()
        .any(|row| row.target_community_id == Some(a)
            && row.metadata_json["result"]["community_state"] == "tombstone"));
    assert!(saved
        .stage_history
        .iter()
        .any(|row| row.target_community_id == Some(b)
            && row.stage == "purge_profile"
            && row.status == "completed"));
}

// An unapproved preview must never run destructively, even before its first stage.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_fresh_preview_never_runs_destructively() {
    let f = media_fixture::fixture_with_roles(&["member", "member", "owner"]).await;
    let preview = Db::from_pool(f.pool.clone())
        .user_deletion_store()
        .create_preview(f.id)
        .await
        .unwrap();
    let uploaders = f.uploader_count().await;
    let options = f.options();
    assert!(options.delete);
    let result = run(
        &f.store,
        preview.id,
        "deleter",
        &options,
        &CancellationToken::new(),
    )
    .await;
    let after = f.store.inspect(preview.id).await.unwrap();
    assert!(result.is_err());
    assert!(after.stage_history.is_empty());
    assert!(!f.deleted.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(f.uploader_count().await, uploaders);
}

// An unapproved preview that meets a quiescing community waits instead of failing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unapproved_preview_waits_on_a_quiescing_community() {
    let f = media_fixture::fixture_with_roles(&["member", "member", "owner"]).await;
    let preview = Db::from_pool(f.pool.clone())
        .user_deletion_store()
        .create_preview(f.id)
        .await
        .unwrap();
    mark_community(&f.pool, Uuid::from_u128(11), "quiescing").await;
    let mut options = f.options();
    options.delete = false;
    let code = run(
        &f.store,
        preview.id,
        "reader",
        &options,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(code, 3);
    let after = f.store.inspect(preview.id).await.unwrap();
    assert!(after.approvals.is_empty());
    let current = after.stage_history.iter().find(|s| s.is_current).unwrap();
    assert_eq!(current.target_community_id, Some(Uuid::from_u128(11)));
    assert_eq!(
        current.metadata_json["waiting"]["community_state"],
        "quiescing"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn no_provider_records_both_skips_and_completes_local_deletion() {
    let f = media_fixture::approved_fixture(&["member", "member"]).await;
    // Model a former member with retained media. Live membership writes need a relay signer.
    sqlx::query("DELETE FROM relay_members WHERE pubkey = $1")
        .bind(f.store.get(f.id).await.unwrap().target)
        .execute(&f.pool)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut options = f.options();
    options.identity = None;
    options.cleanup_verified = false;
    assert_eq!(
        run(&f.store, f.id, "local", &options, &cancel)
            .await
            .unwrap(),
        3
    );
    let waiting = f.store.inspect(f.id).await.unwrap();
    let current = waiting.stage_history.iter().find(|s| s.is_current).unwrap();
    assert_eq!(current.stage, "delete_account");
    crate::user::delete_account::assert_saved_warning(&waiting.stage_history);
    options.cleanup_verified = true;
    assert_eq!(
        run(&f.store, f.id, "finish", &options, &cancel)
            .await
            .unwrap(),
        0
    );
    let saved = f.store.inspect(f.id).await.unwrap();
    assert_eq!(saved.request.status, "completed");
    for name in ["gate_user", "delete_account"] {
        let stage = saved
            .stage_history
            .iter()
            .find(|row| row.stage == name)
            .unwrap();
        assert_eq!(stage.metadata_json["result"], crate::user::gate::skipped());
    }
    crate::user::delete_account::assert_saved_warning(&saved.stage_history);
    assert_eq!(f.uploader_count().await, 0);
}

/// Seed the target's global rows: a moderator role, a listener registration
/// and feedback with no community. A second operator keeps the roster nonempty.
async fn seed_global_rows(pool: &sqlx::PgPool, target: &str) -> String {
    let keeper = nostr::Keys::generate().public_key().to_hex();
    sqlx::query("INSERT INTO relay_operators(pubkey, role, added_by) VALUES (decode($1, 'hex'), 'operator', decode($1, 'hex')), (decode($2, 'hex'), 'moderator', decode($1, 'hex'))")
        .bind(&keeper).bind(target).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO operator_listener_pubkeys(listener_pubkey, target_pubkey) VALUES (decode($1, 'hex'), decode($2, 'hex'))")
        .bind(&keeper).bind(target).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO product_feedback(community_id, event_id, submitter_pubkey, body, event_created_at) VALUES (NULL, decode($1, 'hex'), decode($2, 'hex'), 'feedback', now())")
        .bind("cd".repeat(32)).bind(target).execute(pool).await.unwrap();
    keeper
}

async fn global_row_counts(pool: &sqlx::PgPool, target: &str) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM relay_operators WHERE pubkey = decode($1, 'hex')),
                (SELECT count(*) FROM operator_listener_pubkeys WHERE target_pubkey = decode($1, 'hex')),
                (SELECT count(*) FROM product_feedback WHERE submitter_pubkey = decode($1, 'hex'))",
    )
    .bind(target)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn stage_names(history: &[buzz_db::entity_deletion::EntityStage]) -> Vec<&str> {
    history.iter().map(|row| row.stage.as_str()).collect()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn version_four_plan_purges_global_rows_before_account_deletion() {
    let f = media_fixture::approved_fixture(&["member"]).await;
    let target = f.store.get(f.id).await.unwrap().target;
    sqlx::query("DELETE FROM relay_members WHERE pubkey = $1")
        .bind(&target)
        .execute(&f.pool)
        .await
        .unwrap();
    let keeper = seed_global_rows(&f.pool, &target).await;
    let options = f.options();
    assert_eq!(
        run(
            &f.store,
            f.id,
            "worker",
            &options,
            &CancellationToken::new()
        )
        .await
        .unwrap(),
        0
    );
    let done = f.store.inspect(f.id).await.unwrap();
    assert_eq!(done.request.status, "completed");
    let names = stage_names(&done.stage_history);
    let global = names
        .iter()
        .position(|name| *name == "purge_global")
        .unwrap();
    assert_eq!(names[global + 1], "delete_account", "{names:?}");
    let last = &done.stage_history.last().unwrap().metadata_json["result"];
    assert_eq!(last["summary"]["global_cleanup_not_in_plan"], false);
    assert_eq!(global_row_counts(&f.pool, &target).await, (0, 0, 0));
    let keeper_role: i64 =
        sqlx::query_scalar("SELECT count(*) FROM relay_operators WHERE pubkey = decode($1, 'hex')")
            .bind(&keeper)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(keeper_role, 1);
    // The audit row links the revocation to this request, written with the delete.
    let audit: (Vec<u8>, String, Option<Uuid>) = sqlx::query_as(
        "SELECT actor_pubkey, op, deletion_request_id FROM relay_operator_audit WHERE target_pubkey = decode($1, 'hex')",
    )
    .bind(&target)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        audit,
        (
            // The worker records the relay's signing key when one is configured.
            hex::decode(
                crate::user::account_batches::configured_signer()
                    .unwrap()
                    .map(|keys| keys.public_key().to_hex())
                    .or(options.relay_pubkey.clone())
                    .unwrap()
            )
            .unwrap(),
            "revoke".into(),
            Some(f.id)
        )
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn zero_community_version_four_plan_still_runs_global_cleanup() {
    let f = media_fixture::approved_fixture(&[]).await;
    let target = f.store.get(f.id).await.unwrap().target;
    seed_global_rows(&f.pool, &target).await;
    assert_eq!(
        run(
            &f.store,
            f.id,
            "worker",
            &f.options(),
            &CancellationToken::new()
        )
        .await
        .unwrap(),
        0
    );
    let done = f.store.inspect(f.id).await.unwrap();
    assert_eq!(
        stage_names(&done.stage_history),
        [
            "gate_user",
            "wait_for_draining",
            "purge_media",
            "purge_global",
            "delete_account",
            "wait_for_completion"
        ]
    );
    assert_eq!(global_row_counts(&f.pool, &target).await, (0, 0, 0));
}

/// A plan saved before version 4 completes on its approved path and leaves the
/// global rows for the standalone command.
async fn assert_earlier_plan_skips_global_cleanup(version: u64) {
    let f = media_fixture::approved_fixture_at_version(&["member"], Some(version)).await;
    let target = f.store.get(f.id).await.unwrap().target;
    sqlx::query("DELETE FROM relay_members WHERE pubkey = $1")
        .bind(&target)
        .execute(&f.pool)
        .await
        .unwrap();
    seed_global_rows(&f.pool, &target).await;
    assert_eq!(
        run(
            &f.store,
            f.id,
            "worker",
            &f.options(),
            &CancellationToken::new()
        )
        .await
        .unwrap(),
        0
    );
    let done = f.store.inspect(f.id).await.unwrap();
    assert_eq!(done.request.status, "completed");
    let names = stage_names(&done.stage_history);
    assert!(!names.contains(&"purge_global"), "{names:?}");
    // The operator sees the skipped global tables before verifying cleanup.
    let account = done
        .stage_history
        .iter()
        .find(|stage| stage.stage == "delete_account")
        .unwrap();
    assert_eq!(
        account.metadata_json.get("warning"),
        Some(&buzz_db::user_deletion::table_registry::coverage_gaps_for(
            false
        ))
    );
    let last = &done.stage_history.last().unwrap().metadata_json["result"];
    assert_eq!(last["summary"]["global_cleanup_not_in_plan"], true);
    assert_eq!(global_row_counts(&f.pool, &target).await, (1, 1, 1));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn version_two_plan_keeps_its_approved_path_without_global_cleanup() {
    assert_earlier_plan_skips_global_cleanup(2).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn version_three_plan_keeps_its_approved_path_without_global_cleanup() {
    assert_earlier_plan_skips_global_cleanup(3).await;
}

async fn current_stage_error(f: &media_fixture::Fixture, id: Uuid) -> String {
    let saved = f.store.inspect(id).await.unwrap();
    let current = saved.stage_history.iter().find(|s| s.is_current).unwrap();
    assert_eq!(current.stage, "purge_global");
    current.last_error.clone().unwrap()
}

/// Let a failed request run again without waiting out its retry delay.
async fn skip_retry_delay(f: &media_fixture::Fixture, id: Uuid) {
    sqlx::query("UPDATE entity_deletion_requests SET next_attempt_at = now() WHERE id = $1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
}

// At the row limit a preview needs a higher limit, while deletion keeps what it
// committed and continues at the same limit.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn global_row_limit_gives_advice_that_works_in_each_mode() {
    let f = media_fixture::approved_fixture(&[]).await;
    let target = f.store.get(f.id).await.unwrap().target;
    seed_global_rows(&f.pool, &target).await;
    let cancel = CancellationToken::new();

    let preview = Db::from_pool(f.pool.clone())
        .user_deletion_store()
        .create_preview(f.id)
        .await
        .unwrap();
    let mut options = f.options();
    options.delete = false;
    options.identity = None;
    options.cleanup_verified = false;
    options.max_items = 1;
    for attempt in 0..2 {
        skip_retry_delay(&f, preview.id).await;
        run(&f.store, preview.id, "preview", &options, &cancel)
            .await
            .unwrap_err();
        let error = current_stage_error(&f, preview.id).await;
        assert!(error.contains("higher --max-items"), "{attempt}: {error}");
    }
    skip_retry_delay(&f, preview.id).await;
    options.max_items = 3;
    assert_eq!(
        run(&f.store, preview.id, "preview", &options, &cancel)
            .await
            .unwrap(),
        0
    );
    assert_eq!(global_row_counts(&f.pool, &target).await, (1, 1, 1));

    let mut options = f.options();
    options.max_items = 1;
    for remaining in [(0, 1, 1), (0, 0, 1)] {
        run(&f.store, f.id, "delete", &options, &cancel)
            .await
            .unwrap_err();
        let error = current_stage_error(&f, f.id).await;
        assert!(error.contains("rerun to continue"), "{error}");
        assert_eq!(global_row_counts(&f.pool, &target).await, remaining);
        skip_retry_delay(&f, f.id).await;
    }
    assert_eq!(
        run(&f.store, f.id, "delete", &options, &cancel)
            .await
            .unwrap(),
        0
    );
    assert_eq!(global_row_counts(&f.pool, &target).await, (0, 0, 0));
}
