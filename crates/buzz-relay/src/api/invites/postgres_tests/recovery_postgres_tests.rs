mod postgres_tests {
    use super::super::*;
    use crate::handlers::group_state_postgres_tests::{create_channel, edit_channel, http_auth};
    use crate::handlers::ingest::ingest_event;
    use crate::handlers::side_effects::auto_join_default_channels;
    use buzz_db::Scope;

    // Cancel the real listing query only after PostgreSQL reports that it is
    // blocked by our table lock. No timer or production-only failure hook.
    async fn cancel_blocked_query(pool: &sqlx::PgPool, pattern: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let cancelled: Vec<bool> = sqlx::query_scalar(
                    "SELECT pg_cancel_backend(pid) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' \
                 AND query LIKE $1",
                )
                .bind(pattern)
                .fetch_all(pool)
                .await
                .expect("cancel blocked default-channel listing");
                if !cancelled.is_empty() {
                    assert!(cancelled.into_iter().all(|cancelled| cancelled));
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the admission must reach the actual default-channel listing");
    }

    async fn recovery_fixture(
        label: &str,
        channel_count: usize,
    ) -> (
        Arc<AppState>,
        buzz_core::TenantContext,
        Keys,
        Keys,
        Vec<Uuid>,
    ) {
        let host = format!("join-{label}-{}.example", Uuid::new_v4().simple());
        let state = invite_test_state(&host).await.expect("isolated Postgres");
        let community = state
            .db
            .lookup_community_by_host(Scope::Fleet, &host)
            .await
            .unwrap()
            .unwrap()
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let (owner, member) = (Keys::generate(), Keys::generate());
        let _ = state
            .db
            .add_relay_member(
                Scope::Home(community),
                &owner.public_key().to_hex(),
                "owner",
                None,
                &state.relay_keypair,
            )
            .await
            .unwrap();
        let mut channels = Vec::new();
        for _ in 0..channel_count {
            let channel = create_channel(&state, &tenant, &owner, &[]).await;
            edit_channel(&state, &tenant, &owner, channel, &[&["auto_join", "true"]])
                .await
                .unwrap();
            channels.push(channel);
        }
        assert_eq!(
            state
                .db
                .list_auto_join_channels(Scope::Home(community))
                .await
                .unwrap()
                .iter()
                .map(|channel| channel.id)
                .collect::<Vec<_>>(),
            channels,
            "the failing channel must precede the healthy one",
        );
        let _ = state
            .db
            .add_relay_member_with_default_channels(
                Scope::Home(community),
                &member.public_key().to_hex(),
                "member",
                &member.public_key().to_hex(),
                &state.relay_keypair,
            )
            .await
            .unwrap();
        (state, tenant, owner, member, channels)
    }

    // Target only the connection blocked by this test's transaction, even
    // when another recovery test is running against the same database.
    async fn cancel_query_blocked_by(pool: &sqlx::PgPool, blocker: i32) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let cancelled: Vec<bool> = sqlx::query_scalar(
                    "SELECT pg_cancel_backend(pid) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock' \
                     AND $1 = ANY(pg_blocking_pids(pid))",
                )
                .bind(blocker)
                .fetch_all(pool)
                .await
                .unwrap();
                if !cancelled.is_empty() {
                    assert_eq!(cancelled, [true], "exactly our recovery query was blocked");
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("recovery must reach the held PostgreSQL lock");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_local_failures_continue_later_defaults_and_retain_retry_work() {
        let (state, tenant, _, member, channels) = recovery_fixture("membership", 2).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        let pending = state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .unwrap();
        let mut blocker = state.db.pool().begin().await.unwrap();
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM channels WHERE community_id = $1 AND id = $2 FOR UPDATE")
            .bind(community.as_uuid())
            .bind(channels[0])
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        let retry = tokio::spawn({
            let (state, tenant, member_hex) = (state.clone(), tenant.clone(), member_hex.clone());
            async move { auto_join_default_channels(&tenant, &state, &member_hex, None).await }
        });
        cancel_query_blocked_by(state.db.pool(), blocker_pid).await;
        // Only the first channel fails. Later memberships can write.
        blocker.rollback().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), retry)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, Some("member".into())],
            "a local failure must not strand the later channel",
        );
        assert_eq!(
            state
                .db
                .pending_default_channel_join(Scope::Home(community), &member_hex)
                .await
                .unwrap()
                .unwrap()
                .token,
            pending.token
        );
        auto_join_default_channels(&tenant, &state, &member_hex, None).await;
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [Some("member".into()), Some("member".into())]
        );
        assert!(state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            added_notification_count(&state, community, &member_hex).await,
            2
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn temporary_listing_failure_is_recovered_for_each_admission_path() {
        let host = format!("join-recovery-{}.example", Uuid::new_v4().simple());
        let state = invite_test_state(&host).await.expect("test state");
        let community = state
            .db
            .lookup_community_by_host(Scope::Fleet, &host)
            .await
            .unwrap()
            .unwrap()
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = Keys::generate();
        let _ = state
            .db
            .add_relay_member(
                Scope::Home(community),
                &owner.public_key().to_hex(),
                "owner",
                None,
                &state.relay_keypair,
            )
            .await
            .unwrap();
        let channel = create_channel(&state, &tenant, &owner, &[]).await;
        edit_channel(&state, &tenant, &owner, channel, &[&["auto_join", "true"]])
            .await
            .unwrap();

        for path in ["v1", "v2", "admin"] {
            let member = Keys::generate();
            let member_hex = member.public_key().to_hex();
            let body = match path {
            "v1" => serde_json::json!({"code": forge_v1_invite_code(&state, community, unix_now() + 3600)}).to_string(),
            "v2" => serde_json::json!({"code": mint_code(state.clone(), &host, &owner,
                serde_json::json!({"max_uses": 1})).await}).to_string(),
            _ => String::new(),
        };
            let add = EventBuilder::new(Kind::Custom(9030), "")
                .tags([Tag::public_key(member.public_key())])
                .sign_with_keys(&owner)
                .unwrap();
            let admit = || {
                let (state, host, member, body, tenant, add, owner) = (
                    state.clone(),
                    host.clone(),
                    member.clone(),
                    body.clone(),
                    tenant.clone(),
                    add.clone(),
                    owner.clone(),
                );
                async move {
                    if path == "admin" {
                        let mut auth = http_auth(&owner);
                        if let crate::handlers::ingest::IngestAuth::Http { scopes, .. } = &mut auth
                        {
                            scopes.push(buzz_auth::Scope::AdminUsers);
                        }
                        let result = ingest_event(&state, &tenant, add, auth).await.unwrap();
                        assert!(result.accepted, "{:?}", result.message);
                    } else {
                        let response =
                            post_json(state, &host, "/api/invites/claim", &member, body).await;
                        assert_eq!(response.status(), StatusCode::OK);
                    }
                }
            };
            let mut blocker = state.db.pool().begin().await.unwrap();
            sqlx::query("LOCK TABLE channels IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *blocker)
                .await
                .unwrap();
            let request = tokio::spawn(admit());
            cancel_blocked_query(
                state.db.pool(),
                "%FROM channels%WHERE community_id = $1 AND auto_join%",
            )
            .await;
            tokio::time::timeout(Duration::from_secs(10), request)
                .await
                .unwrap()
                .unwrap();
            blocker.rollback().await.unwrap();
            assert!(state
                .db
                .is_relay_member(Scope::Home(community), &member_hex)
                .await
                .unwrap());
            let pending = state
                .db
                .pending_default_channel_join(Scope::Home(community), &member_hex)
                .await
                .unwrap();
            assert!(
                pending.is_some(),
                "{path}: committed admission lost its retry record"
            );
            assert_eq!(
                channel_roles(&state, community, &[channel], &member).await,
                [None]
            );

            // A retry is already_member (and a single-use v2 invite is exhausted
            // for new claimants), so recovery cannot depend on a fresh insertion.
            admit().await;
            assert_eq!(
                channel_roles(&state, community, &[channel], &member).await,
                [Some("member".to_string())],
                "{path}: retry must finish the join"
            );
            assert!(state
                .db
                .pending_default_channel_join(Scope::Home(community), &member_hex)
                .await
                .unwrap()
                .is_none());
            assert_eq!(
                added_notification_count(&state, community, &member_hex).await,
                1
            );
            let leave = EventBuilder::new(Kind::Custom(9022), "")
                .tags([Tag::parse(["h", &channel.to_string()]).unwrap()])
                .sign_with_keys(&member)
                .unwrap();
            assert!(
                ingest_event(&state, &tenant, leave, http_auth(&member))
                    .await
                    .unwrap()
                    .accepted
            );
            admit().await;
            assert_eq!(
                channel_roles(&state, community, &[channel], &member).await,
                [None]
            );
        }
    }

    /// Recovery preserves a leave made during partial completion, rejects stale
    /// generations after removal/re-addition, and still enforces the original actor.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn pending_join_preserves_leaves_and_fences_old_admissions() {
        let host = format!("join-fence-{}.example", Uuid::new_v4().simple());
        let state = invite_test_state(&host).await.unwrap();
        let community = state
            .db
            .lookup_community_by_host(Scope::Fleet, &host)
            .await
            .unwrap()
            .unwrap()
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let (owner, member) = (Keys::generate(), Keys::generate());
        let member_hex = member.public_key().to_hex();
        for (keys, role) in [(&owner, "owner"), (&member, "member")] {
            let _ = state
                .db
                .add_relay_member_with_default_channels(
                    Scope::Home(community),
                    &keys.public_key().to_hex(),
                    role,
                    &owner.public_key().to_hex(),
                    &state.relay_keypair,
                )
                .await
                .unwrap();
        }
        let a = create_channel(&state, &tenant, &owner, &[]).await;
        let b = create_channel(&state, &tenant, &owner, &[]).await;
        for channel in [a, b] {
            edit_channel(&state, &tenant, &owner, channel, &[&["auto_join", "true"]])
                .await
                .unwrap();
        }
        let old = state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .unwrap()
            .token;
        assert!(state
            .db
            .put_pending_default_member(
                Scope::Channel(community, a),
                &member.public_key().to_bytes(),
                old
            )
            .await
            .unwrap()
            .is_some());
        state
            .db
            .remove_member(
                Scope::Channel(community, a),
                &member.public_key().to_bytes(),
                &member.public_key().to_bytes(),
            )
            .await
            .unwrap();
        auto_join_default_channels(&tenant, &state, &member_hex, None).await;
        assert_eq!(
            channel_roles(&state, community, &[a, b], &member).await,
            [None, Some("member".to_string())]
        );

        let _ = state
            .db
            .remove_relay_member(Scope::Home(community), &member_hex, &state.relay_keypair)
            .await
            .unwrap();
        let _ = state
            .db
            .add_relay_member_with_default_channels(
                Scope::Home(community),
                &member_hex,
                "member",
                &owner.public_key().to_hex(),
                &state.relay_keypair,
            )
            .await
            .unwrap();
        let new = state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .unwrap()
            .token;
        assert_ne!(old, new);
        let c = create_channel(&state, &tenant, &owner, &[]).await;
        edit_channel(&state, &tenant, &owner, c, &[&["auto_join", "true"]])
            .await
            .unwrap();
        assert!(state
            .db
            .put_pending_default_member(
                Scope::Channel(community, c),
                &member.public_key().to_bytes(),
                old
            )
            .await
            .unwrap()
            .is_none());
        state
            .db
            .finish_default_channel_join(Scope::Home(community), &member_hex, old)
            .await
            .unwrap();
        assert_eq!(
            state
                .db
                .pending_default_channel_join(Scope::Home(community), &member_hex)
                .await
                .unwrap()
                .unwrap()
                .token,
            new
        );
        assert!(
            state
                .db
                .put_pending_default_member(
                    Scope::Channel(community, a),
                    &member.public_key().to_bytes(),
                    new
                )
                .await
                .unwrap()
                .is_some(),
            "a fresh roster admission restores a leave from the previous admission"
        );
        // If the failed admin-add is retried by the member, it must still ask the
        // original admin's permission rather than treating the retry as self-join.
        state
            .db
            .ensure_user(Scope::Home(community), &member.public_key().to_bytes())
            .await
            .unwrap();
        sqlx::query(
        "UPDATE users SET channel_add_policy = 'nobody' WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(community.as_uuid())
    .bind(member.public_key().to_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .unwrap();
        auto_join_default_channels(&tenant, &state, &member_hex, None).await;
        assert_eq!(
            channel_roles(&state, community, &[c], &member).await,
            [None]
        );
        assert!(state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .is_none());
    }

    // ---- Home step, then channel steps by the durable outbox job ----

    use crate::handlers::default_channel_join_worker as join_worker;
    use crate::handlers::side_effects::finish_default_channel_joins;
    use crate::test_support::OneCommunity;
    use buzz_db::relay_members::DEFAULT_CHANNEL_JOIN_KIND;
    use tokio_util::sync::CancellationToken;

    /// `(dedup_key, channel_id, state)` of the community's default-channel items.
    async fn join_items(
        state: &AppState,
        community: buzz_core::CommunityId,
    ) -> Vec<(Option<String>, Uuid, String)> {
        sqlx::query_as(
            "SELECT dedup_key, channel_id, state FROM outbox \
             WHERE community_id = $1 AND kind = $2 ORDER BY created_at, id",
        )
        .bind(community.as_uuid())
        .bind(DEFAULT_CHANNEL_JOIN_KIND)
        .fetch_all(state.db.pool())
        .await
        .unwrap()
    }

    /// Make the community's items due and run one tick of the relay's own
    /// worker over that community only.
    async fn run_join_worker(state: &Arc<AppState>, community: buzz_core::CommunityId) {
        sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE community_id = $1")
            .bind(community.as_uuid())
            .execute(state.db.pool())
            .await
            .unwrap();
        let queue = OneCommunity {
            store: state.db.outbox_store(),
            community,
        };
        let handler = join_worker::DefaultChannelJoinHandler::new(state.clone());
        buzz_outbox::Worker::new(queue, handler, join_worker::policy())
            .tick(&CancellationToken::new())
            .await
            .unwrap();
    }

    /// Like [`run_join_worker`], but makes due only the item of the admission
    /// that wrote `token`, so the community's other items stay queued.
    async fn run_join_worker_for(
        state: &Arc<AppState>,
        community: buzz_core::CommunityId,
        token: Uuid,
    ) {
        sqlx::query(
            "UPDATE outbox SET next_attempt_at = now() WHERE community_id = $1 AND dedup_key = $2",
        )
        .bind(community.as_uuid())
        .bind(token.to_string())
        .execute(state.db.pool())
        .await
        .unwrap();
        let queue = OneCommunity {
            store: state.db.outbox_store(),
            community,
        };
        let handler = join_worker::DefaultChannelJoinHandler::new(state.clone());
        buzz_outbox::Worker::new(queue, handler, join_worker::policy())
            .tick(&CancellationToken::new())
            .await
            .unwrap();
    }

    /// Each home writer queues exactly one item in its own transaction, keyed by the
    /// roster token and scoped to the home; a claim by an existing member queues none.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn each_roster_admission_queues_one_durable_item_in_the_home_transaction() {
        let host = format!("join-items-{}.example", Uuid::new_v4().simple());
        let state = invite_test_state(&host).await.expect("test state");
        let community = state
            .db
            .lookup_community_by_host(Scope::Fleet, &host)
            .await
            .unwrap()
            .unwrap()
            .id;
        let owner = Keys::generate();
        let owner_hex = owner.public_key().to_hex();
        let _ = state
            .db
            .add_relay_member(
                Scope::Home(community),
                &owner_hex,
                "owner",
                None,
                &state.relay_keypair,
            )
            .await
            .unwrap();
        assert!(
            join_items(&state, community).await.is_empty(),
            "a roster-only add queues nothing"
        );

        let admin_added = Keys::generate().public_key().to_hex();
        let _ = state
            .db
            .add_relay_member_with_default_channels(
                Scope::Home(community),
                &admin_added,
                "member",
                &owner_hex,
                &state.relay_keypair,
            )
            .await
            .unwrap();
        let claimed = Keys::generate().public_key().to_hex();
        let write = buzz_db::relay_invite::claim_relay_membership_with_owner(
            state.db.pool(),
            community,
            &claimed,
            "member",
            None,
            None,
            &state.relay_keypair,
        )
        .await
        .unwrap();
        assert!(write.outcome.inserted);
        let invited = Keys::generate().public_key().to_hex();
        let minted = state
            .db
            .mint_relay_invite_as_admin(
                Scope::Home(community),
                &owner_hex,
                buzz_db::relay_invite::InviteExpiry::After(3600),
                None,
            )
            .await
            .unwrap();
        let hash = buzz_core::invite::hash_v2_code(&minted.code);
        let write = state
            .db
            .claim_relay_invite_with_owner(
                Scope::Home(community),
                &hash,
                &invited,
                None,
                None,
                &state.relay_keypair,
            )
            .await
            .unwrap();
        assert!(matches!(
            write.outcome.outcome,
            buzz_db::relay_invite::ClaimOutcome::Joined { .. }
        ));

        let items = join_items(&state, community).await;
        assert_eq!(items.len(), 3, "one item per admission: {items:?}");
        for (member, (key, channel, item_state)) in
            [&admin_added, &claimed, &invited].iter().zip(&items)
        {
            let pending = state
                .db
                .pending_default_channel_join(Scope::Home(community), member)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(key.as_deref(), Some(pending.token.to_string().as_str()));
            assert_eq!(*channel, Uuid::nil(), "a home item");
            assert_eq!(item_state, "pending");
        }

        // A repeat claim by a member queues no second item.
        let again = state
            .db
            .claim_relay_invite_with_owner(
                Scope::Home(community),
                &hash,
                &invited,
                None,
                None,
                &state.relay_keypair,
            )
            .await
            .unwrap();
        assert!(matches!(
            again.outcome.outcome,
            buzz_db::relay_invite::ClaimOutcome::AlreadyMember { .. }
        ));
        assert_eq!(join_items(&state, community).await.len(), 3);
    }

    /// Interruption after the home step: the admission committed and no channel step
    /// ran. The worker finishes the joins without the member signing in again, and
    /// running the inline pass and the item twice joins each channel once.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_outbox_job_finishes_joins_after_an_interrupted_admission() {
        let (state, tenant, _, member, channels) = recovery_fixture("job", 2).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, None]
        );
        assert_eq!(join_items(&state, community).await.len(), 1);

        run_join_worker(&state, community).await;
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [Some("member".into()), Some("member".into())]
        );
        assert!(state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .is_none());
        assert!(
            join_items(&state, community).await.is_empty(),
            "a done item is deleted"
        );

        // Duplicate runs: the AUTH retry and a second pass find nothing to do.
        auto_join_default_channels(&tenant, &state, &member_hex, None).await;
        finish_default_channel_joins(&tenant, &state, &member_hex, None, None)
            .await
            .unwrap();
        assert_eq!(
            added_notification_count(&state, community, &member_hex).await,
            2
        );
        for channel in &channels {
            assert_eq!(
                member_joined_notice_count(&state, community, *channel, &member_hex).await,
                1
            );
        }
    }

    /// The inline pass runs first and leaves its item behind; the item's later run
    /// changes nothing, and a leave made in between survives it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_late_item_keeps_a_leave_made_after_the_inline_pass() {
        let (state, tenant, _, member, channels) = recovery_fixture("late", 2).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        auto_join_default_channels(&tenant, &state, &member_hex, None).await;
        assert_eq!(
            join_items(&state, community).await.len(),
            1,
            "the backstop stays queued"
        );
        state
            .db
            .remove_member(
                Scope::Channel(community, channels[0]),
                &member.public_key().to_bytes(),
                &member.public_key().to_bytes(),
            )
            .await
            .unwrap();
        run_join_worker(&state, community).await;
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, Some("member".into())],
            "the late job must not undo the member's leave"
        );
        assert!(join_items(&state, community).await.is_empty());
        assert_eq!(
            added_notification_count(&state, community, &member_hex).await,
            2
        );
    }

    /// Removal and re-admission while steps are pending: both admissions' items run,
    /// each channel is joined once, and only the current admission is finished.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn two_admissions_pending_at_once_join_each_channel_once() {
        let (state, tenant, owner, member, channels) = recovery_fixture("twice", 2).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        let _ = state
            .db
            .remove_relay_member(Scope::Home(community), &member_hex, &state.relay_keypair)
            .await
            .unwrap();
        let _ = state
            .db
            .add_relay_member_with_default_channels(
                Scope::Home(community),
                &member_hex,
                "member",
                &owner.public_key().to_hex(),
                &state.relay_keypair,
            )
            .await
            .unwrap();
        assert_eq!(join_items(&state, community).await.len(), 2);
        run_join_worker(&state, community).await;
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [Some("member".into()), Some("member".into())]
        );
        assert!(join_items(&state, community).await.is_empty());
        assert!(state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .is_none());
        for channel in &channels {
            assert_eq!(
                member_joined_notice_count(&state, community, *channel, &member_hex).await,
                1
            );
        }
    }

    /// Start a pass that pauses before its first channel step.
    async fn paused_pass(
        state: &Arc<AppState>,
        tenant: &buzz_core::TenantContext,
        member_hex: &str,
    ) -> (
        tokio::task::JoinHandle<anyhow::Result<()>>,
        Arc<tokio::sync::Notify>,
    ) {
        let (arrived, release) =
            crate::nip_fi_test_hooks::auto_join_channel_hook::arm(tenant.community());
        let pass = tokio::spawn({
            let (state, tenant, member_hex) =
                (state.clone(), tenant.clone(), member_hex.to_owned());
            async move { finish_default_channel_joins(&tenant, &state, &member_hex, None, None).await }
        });
        tokio::time::timeout(Duration::from_secs(10), arrived)
            .await
            .expect("the pass reaches its first channel")
            .unwrap();
        (pass, release)
    }

    /// The member is removed from the roster after a pass read its admission and
    /// before its channel write: the removal wins. The channel step finds the
    /// admission gone under its roster fence, so there is no membership row and
    /// no join announcement.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn removal_mid_way_stops_the_pass_before_any_channel_write() {
        let (state, tenant, _, member, channels) = recovery_fixture("removed", 2).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        let (pass, release) = paused_pass(&state, &tenant, &member_hex).await;
        let _ = state
            .db
            .remove_relay_member(Scope::Home(community), &member_hex, &state.relay_keypair)
            .await
            .unwrap();
        release.notify_one();
        pass.await.unwrap().unwrap();
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, None]
        );
        for channel in &channels {
            assert_eq!(
                member_joined_notice_count(&state, community, *channel, &member_hex).await,
                0,
                "a removed member is never announced as joined"
            );
        }
        // The item is a no-op for a member who is gone.
        run_join_worker(&state, community).await;
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, None]
        );
        assert!(join_items(&state, community).await.is_empty());
    }

    /// A re-admission mid-way: the old pass writes nothing, and the new
    /// admission's pass joins the channels and finishes its own token.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn re_admission_mid_way_stops_the_old_pass_and_the_new_one_finishes() {
        let (state, tenant, owner, member, channels) = recovery_fixture("readmit", 2).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        let (pass, release) = paused_pass(&state, &tenant, &member_hex).await;
        let _ = state
            .db
            .remove_relay_member(Scope::Home(community), &member_hex, &state.relay_keypair)
            .await
            .unwrap();
        let _ = state
            .db
            .add_relay_member_with_default_channels(
                Scope::Home(community),
                &member_hex,
                "member",
                &owner.public_key().to_hex(),
                &state.relay_keypair,
            )
            .await
            .unwrap();
        let current = state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .unwrap();
        release.notify_one();
        pass.await.unwrap().unwrap();
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, None]
        );
        assert_eq!(
            state
                .db
                .pending_default_channel_join(Scope::Home(community), &member_hex)
                .await
                .unwrap()
                .unwrap()
                .token,
            current.token,
            "the old pass must not finish the new admission"
        );
        finish_default_channel_joins(&tenant, &state, &member_hex, None, None)
            .await
            .unwrap();
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [Some("member".into()), Some("member".into())]
        );
    }

    /// A channel deleted mid-way is skipped; the other channels join and the
    /// admission finishes.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_channel_deleted_mid_way_does_not_strand_the_others() {
        let (state, tenant, _, member, channels) = recovery_fixture("chan-deleted", 2).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        let (pass, release) = paused_pass(&state, &tenant, &member_hex).await;
        assert!(state
            .db
            .soft_delete_channel(Scope::Channel(community, channels[0]))
            .await
            .unwrap());
        release.notify_one();
        pass.await.unwrap().unwrap();
        assert_eq!(
            channel_roles(&state, community, &channels[1..], &member).await,
            [Some("member".into())]
        );
        assert!(state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .is_none());
    }

    /// A community whose deletion has started refuses the channel step: the
    /// pass fails, writes nothing, and keeps the token and its item.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_deleting_community_refuses_the_channel_step_and_keeps_the_retry_record() {
        let (state, tenant, _, member, channels) = recovery_fixture("deleting", 1).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        let (pass, release) = paused_pass(&state, &tenant, &member_hex).await;
        sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
            .bind(community.as_uuid())
            .execute(state.db.pool())
            .await
            .unwrap();
        release.notify_one();
        let result = pass.await.unwrap();
        assert!(
            result.is_err(),
            "the refused channel step is a failure, not a success"
        );
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None]
        );
        assert!(state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .is_some());
        assert_eq!(join_items(&state, community).await.len(), 1);
    }

    /// A re-admission under a stricter actor policy replaces the admission an old
    /// pass read. The old pass must not write for it (that would bypass the new
    /// admission's policy), and the new pass applies the policy.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_re_admission_under_a_denying_policy_cannot_be_bypassed_by_the_old_pass() {
        let (state, tenant, owner, member, channels) = recovery_fixture("deny", 2).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        let (pass, release) = paused_pass(&state, &tenant, &member_hex).await;
        let _ = state
            .db
            .remove_relay_member(Scope::Home(community), &member_hex, &state.relay_keypair)
            .await
            .unwrap();
        let _ = state
            .db
            .add_relay_member_with_default_channels(
                Scope::Home(community),
                &member_hex,
                "member",
                &owner.public_key().to_hex(),
                &state.relay_keypair,
            )
            .await
            .unwrap();
        state
            .db
            .ensure_user(Scope::Home(community), &member.public_key().to_bytes())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE users SET channel_add_policy = 'nobody' WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(community.as_uuid())
        .bind(member.public_key().to_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .unwrap();
        release.notify_one();
        pass.await.unwrap().unwrap();
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, None],
            "the old pass wrote under the new admission's policy"
        );
        for channel in &channels {
            assert_eq!(
                member_joined_notice_count(&state, community, *channel, &member_hex).await,
                0
            );
        }
        // The new admission's own pass applies the policy and finishes.
        finish_default_channel_joins(&tenant, &state, &member_hex, None, None)
            .await
            .unwrap();
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, None]
        );
    }

    /// An item of an older admission does nothing after a re-admission: it must
    /// not complete the newer admission, which has its own item.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_late_item_of_an_older_admission_does_nothing_after_a_re_admission() {
        let (state, tenant, owner, member, channels) = recovery_fixture("late-old", 2).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        let old = state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .unwrap();
        let _ = state
            .db
            .remove_relay_member(Scope::Home(community), &member_hex, &state.relay_keypair)
            .await
            .unwrap();
        let _ = state
            .db
            .add_relay_member_with_default_channels(
                Scope::Home(community),
                &member_hex,
                "member",
                &owner.public_key().to_hex(),
                &state.relay_keypair,
            )
            .await
            .unwrap();
        let new = state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(old.token, new.token);
        let items = join_items(&state, community).await;
        assert_eq!(items.len(), 2, "each admission queued its own item");

        run_join_worker_for(&state, community, old.token).await;
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, None],
            "the older admission's item must not join channels"
        );
        assert_eq!(
            state
                .db
                .pending_default_channel_join(Scope::Home(community), &member_hex)
                .await
                .unwrap()
                .unwrap()
                .token,
            new.token,
            "the older admission's item must not finish the newer admission"
        );

        // The item's own pass, started for the older admission after the newer
        // one replaced it, as when the replacement lands after the worker
        // validated the item and before the pass reads: no join, and the
        // newer admission stays pending.
        finish_default_channel_joins(&tenant, &state, &member_hex, Some(old.token), None)
            .await
            .unwrap();
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None, None],
            "a pass made for the older admission must not run the newer one"
        );
        assert_eq!(
            state
                .db
                .pending_default_channel_join(Scope::Home(community), &member_hex)
                .await
                .unwrap()
                .unwrap()
                .token,
            new.token
        );

        run_join_worker_for(&state, community, new.token).await;
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [Some("member".into()), Some("member".into())]
        );
        assert!(state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .is_none());
    }

    /// Wait until a statement matching `pattern` is blocked on a lock.
    async fn wait_until_blocked(pool: &sqlx::PgPool, pattern: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let blocked: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock' \
                     AND query LIKE $1",
                )
                .bind(pattern)
                .fetch_one(pool)
                .await
                .unwrap();
                if blocked > 0 {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the statement must block on the expected lock");
    }

    /// A real removal and a channel step hold each other's next lock: the removal
    /// holds the member's roster row and waits on the member's agent row (held
    /// by a third transaction), while the channel step holds the channel
    /// membership lock and waits for the roster row. When the third transaction
    /// lets go both finish: no deadlock, and nothing is left in `channel_members`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_removal_and_a_channel_step_waiting_on_each_other_finish_without_deadlock() {
        let (state, tenant, _, member, channels) = recovery_fixture("no-deadlock", 1).await;
        let community = tenant.community();
        let member_hex = member.public_key().to_hex();
        let admission = state
            .db
            .pending_default_channel_join(Scope::Home(community), &member_hex)
            .await
            .unwrap()
            .unwrap();
        // The member owns an agent, which a removal locks after the member's own row.
        let agent = Keys::generate();
        let agent_hex = agent.public_key().to_hex();
        let _ = state
            .db
            .add_relay_member(
                Scope::Home(community),
                &agent_hex,
                "member",
                None,
                &state.relay_keypair,
            )
            .await
            .unwrap();
        state
            .db
            .ensure_user(Scope::Home(community), &agent.public_key().to_bytes())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE users SET agent_owner_pubkey = $3 WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(community.as_uuid())
        .bind(agent.public_key().to_bytes().as_slice())
        .bind(member.public_key().to_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .unwrap();
        let mut third = state.db.pool().begin().await.unwrap();
        sqlx::query(
            "SELECT 1 FROM relay_members WHERE community_id = $1 AND pubkey = $2 FOR UPDATE",
        )
        .bind(community.as_uuid())
        .bind(&agent_hex)
        .fetch_one(&mut *third)
        .await
        .unwrap();

        let removal = tokio::spawn({
            let (state, member_hex) = (state.clone(), member_hex.clone());
            async move {
                state
                    .db
                    .remove_relay_member(Scope::Home(community), &member_hex, &state.relay_keypair)
                    .await
            }
        });
        wait_until_blocked(state.db.pool(), "%FOR UPDATE OF m%").await;
        let step = tokio::spawn({
            let (state, member) = (state.clone(), member.public_key().to_bytes());
            let channel = channels[0];
            async move {
                state
                    .db
                    .put_pending_default_member(
                        Scope::Channel(community, channel),
                        &member,
                        admission.token,
                    )
                    .await
            }
        });
        wait_until_blocked(state.db.pool(), "%FOR SHARE%").await;
        third.rollback().await.unwrap();

        let removed = tokio::time::timeout(Duration::from_secs(10), removal)
            .await
            .expect("the removal finishes")
            .unwrap()
            .expect("the removal is not a deadlock victim");
        let _ = removed;
        let joined = tokio::time::timeout(Duration::from_secs(10), step)
            .await
            .expect("the channel step finishes")
            .unwrap()
            .expect("the channel step is not a deadlock victim");
        assert!(joined.is_none(), "the removal won: nothing is written");
        assert_eq!(
            channel_roles(&state, community, &channels, &member).await,
            [None]
        );
    }
}
