mod postgres_tests {
    use super::super::*;
    use buzz_conformance::nip_fi::{
        check_fi_trace, Expect, FiAction, FiRole, FiStep, FiTracer, FiVerdict,
    };
    use buzz_core::kind::{KIND_NIP_FI_ALLOWLIST_ADD, KIND_NIP_FI_ALLOWLIST_REMOVE};

    #[derive(Default)]
    struct VecFiTracer(Mutex<Vec<FiStep>>);

    impl FiTracer for VecFiTracer {
        fn record(&self, step: FiStep) {
            self.0.lock().expect("trace").push(step);
        }
    }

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
            Arc::get_mut(&mut state).expect("exclusive state").fi_tracer = trace.clone();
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
            let path = "/api/nip-fi/allowlist";
            let body = serde_json::to_string(event).unwrap();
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
}
