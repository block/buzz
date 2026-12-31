mod postgres_tests {
    use super::super::*;
    use buzz_conformance::nip_fi::{check_fi_trace, Expect, FiAction, FiRole, FiStep, FiVerdict};
    use buzz_core::kind::{KIND_NIP_FI_ALLOWLIST_ADD, KIND_NIP_FI_ALLOWLIST_REMOVE};

    use crate::conformance::nip_fi::VecFiTracer;

    struct Fixture {
        state: Arc<AppState>,
        trace: Arc<VecFiTracer>,
        operator: Keys,
        owner: Keys,
        host: String,
        community: CommunityId,
    }

    impl Fixture {
        async fn new() -> Self {
            Self::in_mode(buzz_core::nip_fi::NipFiMode::Off).await
        }

        async fn in_mode(mode: buzz_core::nip_fi::NipFiMode) -> Self {
            let operator = Keys::generate();
            let redis_url =
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_owned());
            let mut state = operator_test_state_with_policy_and_redis(
                std::slice::from_ref(&operator),
                None,
                &redis_url,
            )
            .await
            .expect("allowlist trace tests require Postgres and Redis");
            let trace = Arc::new(VecFiTracer::default());
            let exclusive = Arc::get_mut(&mut state).expect("exclusive state");
            exclusive.fi_tracer = trace.clone();
            let mut config = (*exclusive.config).clone();
            config.nip_fi.mode = mode;
            exclusive.config = Arc::new(config);
            let owner = Keys::generate();
            let host = format!("fi-trace-{}.example.org", Uuid::new_v4().simple());
            assert_eq!(
                provision_community(state.clone(), &operator, &host, &owner)
                    .await
                    .status(),
                StatusCode::OK
            );
            let community = state
                .db
                .lookup_community_by_host(Scope::Fleet, &host)
                .await
                .expect("lookup community")
                .expect("community exists")
                .id;
            Self {
                state,
                trace,
                operator,
                owner,
                host,
                community,
            }
        }

        async fn roster(&self, keys: &Keys, role: &str) {
            assert!(
                self.state
                    .db
                    .add_relay_member(
                        Scope::Home(self.community),
                        &keys.public_key().to_hex(),
                        role,
                        None,
                        &self.state.relay_keypair,
                    )
                    .await
                    .expect("roster write")
                    .outcome
            );
        }

        fn command(&self, editor: &Keys, target: &Keys, add: bool) -> nostr::Event {
            let kind = if add {
                KIND_NIP_FI_ALLOWLIST_ADD
            } else {
                KIND_NIP_FI_ALLOWLIST_REMOVE
            };
            EventBuilder::new(Kind::Custom(kind as u16), "")
                .tags([
                    Tag::parse(["p", &target.public_key().to_hex()]).unwrap(),
                    Tag::parse(["aud", &format!("https://{}", self.host)]).unwrap(),
                ])
                .sign_with_keys(editor)
                .unwrap()
        }

        /// POST a signed command; the answer's status and error code.
        async fn send(&self, editor: &Keys, event: &nostr::Event) -> (StatusCode, Value) {
            self.send_body(editor, serde_json::to_string(event).unwrap())
                .await
        }

        async fn send_body(&self, editor: &Keys, body: String) -> (StatusCode, Value) {
            let path = "/api/nip-fi/allowlist";
            let auth = nip98_auth_header(
                editor,
                &format!("https://{}{path}", self.host),
                "POST",
                Some(body.as_bytes()),
            );
            let response = build_router(self.state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .header(header::HOST, &self.host)
                        .header(header::AUTHORIZATION, auth)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            (response.status(), read_json(response).await)
        }

        async fn edit(&self, editor: &Keys, target: &Keys, add: bool) -> (StatusCode, Value) {
            self.send(editor, &self.command(editor, target, add)).await
        }

        async fn switch(&self, host: &str, enabled: bool) -> StatusCode {
            let body = serde_json::json!({
                "community_id": self.community.to_string(),
                "expected_host": host,
                "enabled": enabled,
            });
            signed_operator_request(
                self.state.clone(),
                &self.operator,
                "POST",
                "/operator/communities/nip-fi-allowlist",
                Some(body.to_string()),
            )
            .await
            .status()
        }

        /// Run the switch as operator command `id` (one signer executes it).
        async fn switch_command(&self, id: Uuid, enabled: bool) -> StatusCode {
            let body = serde_json::json!({
                "kind": "nip_fi_allowlist",
                "intent": {
                    "community_id": self.community.to_string(),
                    "expected_host": self.host,
                    "enabled": enabled,
                },
            });
            signed_operator_request(
                self.state.clone(),
                &self.operator,
                "POST",
                &format!("/operator/commands/{id}/propose"),
                Some(body.to_string()),
            )
            .await
            .status()
        }

        fn take(&self) -> Vec<FiStep> {
            std::mem::take(&mut *self.trace.0.lock().unwrap())
        }
    }

    fn code(answer: &(StatusCode, Value)) -> (StatusCode, &str) {
        (
            answer.0,
            answer.1["error"]
                .as_str()
                .or(answer.1["accepted"].as_bool().map(|_| "accepted"))
                .unwrap_or("?"),
        )
    }

    /// One edit step's decision fields: (kind, role, verdict).
    fn edit_of(step: &FiStep) -> (&'static str, FiRole, FiVerdict) {
        match &step.action {
            FiAction::Grant { role, verdict, .. } | FiAction::Remove { role, verdict, .. } => {
                (step.action.kind(), *role, *verdict)
            }
            other => panic!("expected an edit step, got {other:?}"),
        }
    }

    /// Replaying a disable command's outstanding effect after a re-enable
    /// records no switch, so the owner's next grant still replays as legal,
    /// and still closes the retired issuer's sessions.
    /// Mutation: trace on replay in `nip_fi_allowlist::after_commit` → RED.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres and Redis"]
    async fn a_replayed_disable_keeps_the_next_grant_legal() {
        let f = Fixture::new().await;
        let disable = Uuid::new_v4();
        assert_eq!(f.switch_command(Uuid::new_v4(), true).await, StatusCode::OK);
        assert_eq!(f.switch_command(disable, false).await, StatusCode::OK);
        assert_eq!(f.switch_command(Uuid::new_v4(), true).await, StatusCode::OK);
        // A session of the retired issuer, opened after the first disable.
        let issuer = format!(
            "{}https://{}",
            buzz_core::nip_fi::VIRTUAL_ISSUER_PREFIX,
            f.host
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let conn_id = Uuid::new_v4();
        let mgr = &f.state.conn_manager;
        mgr.register(
            conn_id,
            tokio::sync::mpsc::channel(8).0,
            tokio::sync::mpsc::channel(8).0,
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            f.community,
            Arc::new(std::sync::atomic::AtomicU8::new(0)),
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );
        mgr.set_authenticated_identity(
            conn_id,
            vec![7u8; 32],
            Some(crate::nip_fi_core::NipFiSession::virtual_for_test(
                &issuer, None, 3,
            )),
        );
        sqlx::query(
            "UPDATE operator_commands SET effects_pending = jsonb_build_object( \
             'effect', 'nip_fi_allowlist', 'enabled', false, \
             'retired', jsonb_build_object('issuer', $2::text, 'through', 8)) WHERE id = $1",
        )
        .bind(disable)
        .bind(&issuer)
        .execute(f.state.db.pool())
        .await
        .expect("owe the disable's effect");
        assert!(!cancel.is_cancelled());
        assert_eq!(f.switch_command(disable, false).await, StatusCode::OK);
        assert!(
            cancel.is_cancelled(),
            "the replay closes the retired session"
        );
        let listed = Keys::generate();
        assert_eq!(
            code(&f.edit(&f.owner, &listed, true).await),
            (StatusCode::OK, "accepted")
        );
        let community = format!("https://{}", f.host);
        check_fi_trace(
            &f.take(),
            &[Expect::at("grant", FiVerdict::Allow, &community)],
        )
        .expect("the trace still sees the list on");
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres and Redis"]
    async fn invalid_commands_finish_the_access_log_before_mutation() {
        let f = Fixture::new().await;
        let wrong_kind = EventBuilder::new(Kind::TextNote, "")
            .sign_with_keys(&f.owner)
            .unwrap();
        for body in ["{".to_owned(), serde_json::to_string(&wrong_kind).unwrap()] {
            let (guard, out) = crate::access::tests::capture_scoped();
            let answer = f.send_body(&f.owner, body).await;
            drop(guard);
            assert_eq!(code(&answer), (StatusCode::BAD_REQUEST, "invalid_event"));
            let lines = out.lines();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_eq!(lines[0]["outcome"], "failed");
            assert_eq!(lines[0]["reason"], "invalid_event");
            assert!(
                f.take().is_empty(),
                "parse errors precede the store decision"
            );
        }
    }

    /// Every management decision the relay returns is recorded once, with
    /// the roster role read in the mutation transaction, and the recorded
    /// trace passes the independent replay checker.
    /// - A member and a nonmember record different roles, both denied
    ///   before the switch is consulted (`403 authorization_denied` while
    ///   the allowlist is off).
    /// - An owner while off records Owner/deny with `allowlist_disabled`.
    /// - Only 200 `accepted` records allow; 409 replay records deny.
    /// - A switch for the wrong host is 404 and records deny.
    ///
    /// Mutations: role filter back in SQL (member reads as nonmember),
    /// every outcome as allow, the operator switch as allow on a miss.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn management_decisions_replay_with_the_transaction_role() {
        let f = Fixture::new().await;
        let [admin, member, outsider, listed] = std::array::from_fn(|_| Keys::generate());
        f.roster(&admin, "admin").await;
        f.roster(&member, "member").await;

        // Off: roster authority is decided first, then the switch.
        let off = [
            (&member, "authorization_denied", FiRole::Member),
            (&outsider, "authorization_denied", FiRole::Nonmember),
            (&f.owner, "allowlist_disabled", FiRole::Owner),
        ];
        for (editor, error, _) in off {
            let answer = f.edit(editor, &listed, true).await;
            assert_eq!(code(&answer), (StatusCode::FORBIDDEN, error), "{answer:?}");
        }
        let steps = f.take();
        assert_eq!(
            steps.iter().map(edit_of).collect::<Vec<_>>(),
            off.iter()
                .map(|(_, _, role)| ("grant", *role, FiVerdict::Deny))
                .collect::<Vec<_>>(),
            "denials record the transaction's role"
        );
        let mut trace = steps;

        assert_eq!(
            f.switch("other.example.org", true).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(f.switch(&f.host, true).await, StatusCode::OK);
        let steps = f.take();
        assert!(
            matches!(
                steps.as_slice(),
                [
                    FiStep {
                        action: FiAction::Enable {
                            verdict: FiVerdict::Deny,
                            operator: true,
                            ..
                        },
                        ..
                    },
                    FiStep {
                        action: FiAction::Enable {
                            verdict: FiVerdict::Allow,
                            operator: true,
                            ..
                        },
                        ..
                    },
                ]
            ),
            "{steps:?}"
        );
        trace.extend(steps);

        let grant = f.command(&f.owner, &listed, true);
        let answers = [
            f.send(&f.owner, &grant).await,
            f.send(&f.owner, &grant).await,
            f.edit(&member, &listed, false).await,
            f.edit(&admin, &listed, false).await,
        ];
        assert_eq!(
            answers.iter().map(code).collect::<Vec<_>>(),
            [
                (StatusCode::OK, "accepted"),
                (StatusCode::CONFLICT, "event_replayed"),
                (StatusCode::FORBIDDEN, "authorization_denied"),
                (StatusCode::OK, "accepted"),
            ]
        );
        let steps = f.take();
        assert_eq!(
            steps.iter().map(edit_of).collect::<Vec<_>>(),
            [
                ("grant", FiRole::Owner, FiVerdict::Allow),
                ("grant", FiRole::Owner, FiVerdict::Deny),
                ("remove", FiRole::Member, FiVerdict::Deny),
                ("remove", FiRole::Admin, FiVerdict::Allow),
            ],
            "only an accepted edit records allow"
        );
        trace.extend(steps);

        assert_eq!(f.switch(&f.host, false).await, StatusCode::OK);
        trace.extend(f.take());

        let community = format!("https://{}", f.host);
        let required = [
            Expect::at("grant", FiVerdict::Deny, &community),
            Expect::at("grant", FiVerdict::Allow, &community),
            Expect::at("remove", FiVerdict::Allow, &community),
            Expect::at("enable", FiVerdict::Allow, &community),
            Expect::at("disable", FiVerdict::Allow, &community),
        ];
        // Preserve the relay trace under --nocapture and replay the exported bytes.
        let mut jsonl = String::new();
        for step in &trace {
            jsonl.push_str(&serde_json::to_string(step).expect("serialize FI step"));
            jsonl.push('\n');
        }
        println!("\n{jsonl}");
        let recorded: Vec<FiStep> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).expect("decode FI step"))
            .collect();
        assert_eq!(recorded, trace);
        check_fi_trace(&recorded, &required).expect("relay management trace replays");
    }

    /// Revocations reach peers in every mode: a shadow pod publishes an
    /// edit's removal and a community disable on the main disconnect
    /// channel, which enforce and off pods subscribe to, never the shadow
    /// one. The disable is one message, `virtual_through` covering the
    /// newest retired generation, however many keys are listed.
    /// Mutations: publishing on the mode's channel sends both to the shadow
    /// channel; one message per key publishes three for the disable.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn shadow_pod_publishes_virtual_revocations_on_the_main_channel() {
        use buzz_pubsub::conn_control::{
            NIP_FI_DISCONNECT_CHANNEL, NIP_FI_SHADOW_DISCONNECT_CHANNEL,
        };
        use futures::StreamExt;

        let f = Fixture::in_mode(buzz_core::nip_fi::NipFiMode::Shadow).await;
        let issuer = format!(
            "{}https://{}",
            buzz_core::nip_fi::VIRTUAL_ISSUER_PREFIX,
            f.host
        );
        let client = redis::Client::open(f.state.config.redis_url.as_str()).expect("redis url");
        let mut pubsub = client.get_async_pubsub().await.expect("redis pubsub");
        for channel in [NIP_FI_DISCONNECT_CHANNEL, NIP_FI_SHADOW_DISCONNECT_CHANNEL] {
            pubsub.subscribe(channel).await.expect("subscribe");
        }
        let mut heard = pubsub.into_on_message();
        // The next revocation for this community; other tests share Redis.
        macro_rules! next {
            () => {
                loop {
                    let message =
                        tokio::time::timeout(std::time::Duration::from_secs(10), heard.next())
                            .await
                            .expect("a revocation is published")
                            .expect("subscription open");
                    let payload: String = message.get_payload().expect("payload");
                    let decoded = buzz_pubsub::decode_nip_fi_disconnect(&payload).expect("decode");
                    if decoded.issuer == issuer {
                        break (message.get_channel_name().to_owned(), decoded);
                    }
                }
            };
        }

        assert_eq!(f.switch(&f.host, true).await, StatusCode::OK);
        let keys: [Keys; 4] = std::array::from_fn(|_| Keys::generate());
        for key in &keys {
            assert_eq!(
                code(&f.edit(&f.owner, key, true).await),
                (StatusCode::OK, "accepted")
            );
        }
        let scope = Scope::Home(f.community);
        let removed = f
            .state
            .db
            .nip_fi_virtual_grant(scope.clone(), keys[0].public_key().as_bytes())
            .await
            .unwrap()
            .expect("listed");
        let newest = f
            .state
            .db
            .nip_fi_virtual_grant(scope, keys[3].public_key().as_bytes())
            .await
            .unwrap()
            .expect("listed");
        assert_eq!(
            code(&f.edit(&f.owner, &keys[0], false).await),
            (StatusCode::OK, "accepted")
        );
        let (channel, edit) = next!();
        assert_eq!(channel, NIP_FI_DISCONNECT_CHANNEL);
        assert_eq!(edit.pubkey_bytes, keys[0].public_key().to_bytes());
        assert_eq!(edit.virtual_generation, Some(removed));

        assert_eq!(f.switch(&f.host, false).await, StatusCode::OK);
        let (channel, disable) = next!();
        assert_eq!(channel, NIP_FI_DISCONNECT_CHANNEL);
        assert!(disable.pubkey_bytes.is_empty());
        assert_eq!(disable.virtual_generation, None);
        assert_eq!(disable.virtual_through, Some(newest));

        // A sentinel published after the disable is the next message heard,
        // so the disable sent exactly one.
        assert_eq!(f.switch(&f.host, true).await, StatusCode::OK);
        assert_eq!(
            code(&f.edit(&f.owner, &keys[1], false).await),
            (StatusCode::OK, "accepted")
        );
        let (_, sentinel) = next!();
        assert_eq!(sentinel.pubkey_bytes, keys[1].public_key().to_bytes());
    }
}
