mod postgres_tests {
    use super::super::*;
    use crate::state::{CommunityConnectionControl, CommunityConnectionGuard};
    use tokio_util::sync::CancellationToken;

    const PATH: &str = "/operator/communities/members";

    struct Fixture {
        state: Arc<AppState>,
        operator: Keys,
        owner: Keys,
        community: CommunityId,
    }

    /// Test state on the lane's Redis, so cross-pod disconnects publish.
    async fn live_state(operator: &Keys) -> Option<Arc<AppState>> {
        let redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_owned());
        operator_test_state_with_policy_and_redis(std::slice::from_ref(operator), None, &redis_url)
            .await
    }

    async fn fixture() -> Option<Fixture> {
        let operator = Keys::generate();
        let state = live_state(&operator).await?;
        let owner = Keys::generate();
        let host = format!("members-{}.example", Uuid::new_v4().simple());
        assert_eq!(
            provision_community(state.clone(), &operator, &host, &owner)
                .await
                .status(),
            StatusCode::OK
        );
        let community = state
            .db
            .lookup_community_by_host(buzz_db::Scope::Fleet, &host)
            .await
            .expect("lookup community")
            .expect("community exists")
            .id;
        Some(Fixture {
            state,
            operator,
            owner,
            community,
        })
    }

    impl Fixture {
        async fn write_as(&self, signer: &Keys, pubkey: &str, action: &str) -> (StatusCode, Value) {
            let body = serde_json::json!({
                "community_id": self.community.to_string(),
                "pubkey": pubkey,
                "action": action,
            });
            let response = signed_operator_request(
                self.state.clone(),
                signer,
                "POST",
                PATH,
                Some(body.to_string()),
            )
            .await;
            (response.status(), read_json(response).await)
        }

        async fn write(&self, keys: &Keys, action: &str) -> (StatusCode, Value) {
            self.write_as(&self.operator, &keys.public_key().to_hex(), action)
                .await
        }

        async fn list(&self, signer: &Keys, query: &str) -> (StatusCode, Value) {
            let path = format!("{PATH}?community_id={}{query}", self.community);
            let response =
                signed_operator_request(self.state.clone(), signer, "GET", &path, None).await;
            (response.status(), read_json(response).await)
        }

        async fn role(&self, keys: &Keys) -> Option<String> {
            self.state
                .db
                .get_relay_member(
                    buzz_db::Scope::Home(self.community),
                    &keys.public_key().to_hex(),
                )
                .await
                .expect("member lookup")
                .map(|m| m.role)
        }

        /// A live socket bound to `keys` in this community.
        fn socket(&self, keys: &Keys) -> (CommunityConnectionControl, CommunityConnectionGuard) {
            let control = CommunityConnectionControl::new(CancellationToken::new());
            control.bind_pubkey(keys.public_key().to_bytes());
            let guard = self.state.community_connections.register(
                Uuid::new_v4(),
                self.community,
                control.clone(),
            );
            (control, guard)
        }

        /// A root WebSocket authenticated as `keys`; the receiver gets its
        /// control frames, including the close reason.
        fn root_socket(
            &self,
            keys: &Keys,
        ) -> (
            tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
            CancellationToken,
        ) {
            let (tx, _rx) = tokio::sync::mpsc::channel(4);
            let (ctrl, ctrl_rx) = tokio::sync::mpsc::channel(4);
            let (terminal, _terminal_rx) = tokio::sync::mpsc::channel(1);
            let cancel = CancellationToken::new();
            let conn_id = Uuid::new_v4();
            self.state.conn_manager.register(
                conn_id,
                tx,
                ctrl,
                terminal,
                None,
                cancel.clone(),
                self.community,
                Arc::new(std::sync::atomic::AtomicU8::new(0)),
                Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
                3,
                CommunityConnectionControl::new(cancel.clone()),
            );
            self.state
                .conn_manager
                .set_authenticated_pubkey(conn_id, keys.public_key().to_bytes().to_vec());
            (ctrl_rx, cancel)
        }

        /// `agent` owned by `owner`, the link `revoke_live_access` sweeps.
        async fn own_agent(&self, owner: &Keys, agent: &Keys) {
            for keys in [owner, agent] {
                self.state
                    .db
                    .ensure_user(
                        buzz_db::Scope::Home(self.community),
                        keys.public_key().as_bytes(),
                    )
                    .await
                    .expect("ensure user");
            }
            assert!(self
                .state
                .db
                .set_agent_owner(
                    buzz_db::Scope::Home(self.community),
                    agent.public_key().as_bytes(),
                    owner.public_key().as_bytes(),
                )
                .await
                .expect("set agent owner"));
        }
    }

    /// Add makes a member, remove takes them out and closes their and their
    /// agents' sockets, and repeating either is a no-op.
    /// Mutation: drop the revoke from the shared remove → sockets stay open → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn operator_adds_and_removes_a_member_idempotently() {
        let Some(f) = fixture().await else {
            return;
        };
        let [member, agent, bystander] = std::array::from_fn(|_| Keys::generate());

        let (status, json) = f.write(&member, "add").await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["changed"], true);
        assert_eq!(f.role(&member).await.as_deref(), Some("member"));
        let (status, json) = f.write(&member, "add").await;
        assert_eq!(
            (status, &json["changed"]),
            (StatusCode::OK, &Value::Bool(false))
        );

        f.own_agent(&member, &agent).await;
        let (member_socket, _g1) = f.socket(&member);
        let (agent_socket, _g2) = f.socket(&agent);
        let (bystander_socket, _g3) = f.socket(&bystander);

        let (status, json) = f.write(&member, "remove").await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["changed"], true);
        assert_eq!(f.role(&member).await, None);
        assert!(member_socket.cancellation_token().is_cancelled());
        assert!(agent_socket.cancellation_token().is_cancelled());
        assert!(!bystander_socket.cancellation_token().is_cancelled());

        // A repeat remove changes nothing but still closes a socket that
        // reappeared, so a retry finishes an incomplete revoke.
        let (late_socket, _g4) = f.socket(&agent);
        let (status, json) = f.write(&member, "remove").await;
        assert_eq!(
            (status, &json["changed"]),
            (StatusCode::OK, &Value::Bool(false))
        );
        assert!(late_socket.cancellation_token().is_cancelled());
    }

    /// A removed member's socket gets a NIP-01 OK with the all-zero event ID,
    /// since no event caused the removal, before it closes.
    /// Mutation: pass a UUID as the cause → event ID is not 64 hex → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn removal_closes_the_socket_with_an_all_zero_ok() {
        let Some(f) = fixture().await else {
            return;
        };
        let member = Keys::generate();
        assert_eq!(f.write(&member, "add").await.0, StatusCode::OK);
        let (mut frames, cancel) = f.root_socket(&member);

        assert_eq!(f.write(&member, "remove").await.0, StatusCode::OK);
        assert!(cancel.is_cancelled());
        let axum::extract::ws::Message::Text(frame) = frames.try_recv().expect("close frame")
        else {
            panic!("expected a text frame");
        };
        let frame: Value = serde_json::from_str(&frame).expect("frame json");
        assert_eq!(
            frame,
            serde_json::json!([
                "OK",
                "0".repeat(64),
                false,
                "restricted: you were removed from this relay"
            ])
        );
    }

    /// The operator removes admins but never the owner.
    /// Mutation: remove with admin authority → admin removal refused → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn operator_removes_admins_but_not_the_owner() {
        let Some(f) = fixture().await else {
            return;
        };
        let admin = Keys::generate();
        f.state
            .db
            .add_relay_member(
                buzz_db::Scope::Home(f.community),
                &admin.public_key().to_hex(),
                "admin",
                None,
                &f.state.relay_keypair,
            )
            .await
            .map(|write| write.outcome)
            .expect("seed admin");

        let (status, json) = f.write(&admin, "remove").await;
        assert_eq!(
            (status, &json["changed"]),
            (StatusCode::OK, &Value::Bool(true))
        );
        let (status, json) = f.write(&f.owner, "remove").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json["code"], "is_owner");
        assert_eq!(f.role(&f.owner).await.as_deref(), Some("owner"));
    }

    /// Only an operator may read or write the roster, and bad input gets a
    /// coded refusal.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn member_routes_refuse_non_operators_and_bad_input() {
        let Some(f) = fixture().await else {
            return;
        };
        let target = Keys::generate();
        let (status, json) = f
            .write_as(&f.owner, &target.public_key().to_hex(), "add")
            .await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_operator"))
        );
        assert_eq!(f.role(&target).await, None);
        let (status, json) = f.list(&f.owner, "&limit=nope").await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_operator"))
        );

        let upper = target.public_key().to_hex().to_ascii_uppercase();
        let (status, json) = f.write_as(&f.operator, &upper, "add").await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["pubkey"], target.public_key().to_hex());
        assert_eq!(f.role(&target).await.as_deref(), Some("member"));

        let (status, json) = f.write_as(&f.operator, "not-a-key", "add").await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_request"))
        );
        for query in ["&limit=0", "&limit=501", "&after=zz"] {
            let (status, json) = f.list(&f.operator, query).await;
            assert_eq!(
                (status, json["code"].as_str()),
                (StatusCode::BAD_REQUEST, Some("invalid_request")),
                "{query}"
            );
        }
    }

    /// A removal whose owned-agent lookup fails reports `revoke_incomplete`,
    /// even when the row is already gone, and a retry once the lookup works
    /// closes the agent. The lookup fails because `users` is renamed in an
    /// isolated schema, so the member write itself still succeeds.
    /// Mutation: ignore the revoke error on the already-removed arm → 200 → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn retried_removal_reports_and_finishes_an_incomplete_revoke() {
        use sqlx::postgres::PgConnectOptions;

        let operator = Keys::generate();
        let Some(mut state) = live_state(&operator).await else {
            return;
        };
        let admin = state.db.pool().clone();
        let schema = format!("member_revoke_{}", Uuid::new_v4().simple());
        let tables = [
            "users",
            "community_bans",
            "relay_invites",
            "relay_members",
            "join_policy_acceptances",
            "communities",
            "events",
            "event_mentions",
            // An admission queues its default-channel job in the home transaction.
            "outbox",
        ];
        let mut ddl = format!("CREATE SCHEMA {schema};");
        for table in tables {
            ddl += &format!(" CREATE TABLE {schema}.{table} (LIKE public.{table} INCLUDING ALL);");
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
            .execute(&admin)
            .await
            .expect("create schema");
        let pool = sqlx::PgPool::connect_with(
            crate::test_support::database_url()
                .parse::<PgConnectOptions>()
                .expect("database url")
                .options([("search_path", schema.as_str())]),
        )
        .await
        .expect("schema pool");
        Arc::get_mut(&mut state).expect("unique state").db = buzz_db::Db::from_pool(pool);

        let community = CommunityId::from_uuid(Uuid::new_v4());
        let host = format!("member-revoke-{}.example", Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {schema}.communities (id, host) VALUES ($1, $2)"
        )))
        .bind(community.as_uuid())
        .bind(&host)
        .execute(&admin)
        .await
        .expect("seed community");
        let f = Fixture {
            state,
            operator,
            owner: Keys::generate(),
            community,
        };
        let (member, agent) = (Keys::generate(), Keys::generate());
        assert_eq!(f.write(&member, "add").await.0, StatusCode::OK);
        f.own_agent(&member, &agent).await;
        assert_eq!(f.write(&member, "remove").await.0, StatusCode::OK);

        // The row is gone; a late agent socket remains, and the lookup that
        // would find it fails.
        let (agent_socket, _guard) = f.socket(&agent);
        let rename = |from: &str, to: &str| format!("ALTER TABLE {schema}.{from} RENAME TO {to}");
        sqlx::raw_sql(sqlx::AssertSqlSafe(rename("users", "users_unavailable")))
            .execute(&admin)
            .await
            .expect("break the owned-agent lookup");
        let (status, json) = f.write(&member, "remove").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert_eq!(json["code"], "revoke_incomplete");
        assert!(!agent_socket.cancellation_token().is_cancelled());

        sqlx::raw_sql(sqlx::AssertSqlSafe(rename("users_unavailable", "users")))
            .execute(&admin)
            .await
            .expect("restore the owned-agent lookup");
        let (status, json) = f.write(&member, "remove").await;
        assert_eq!(
            (status, &json["changed"]),
            (StatusCode::OK, &Value::Bool(false))
        );
        assert!(agent_socket.cancellation_token().is_cancelled());

        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .expect("drop schema");
    }

    /// A removal whose cross-pod disconnect can't be published still closes
    /// this pod's sockets but reports 503, and a retry once Redis is back
    /// publishes it and succeeds.
    /// Mutation: fire-and-forget the publish → first remove returns 200 → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn removal_reports_an_unpublished_cross_pod_disconnect() {
        let Some(live) = fixture().await else {
            return;
        };
        let (member, agent) = (Keys::generate(), Keys::generate());
        assert_eq!(live.write(&member, "add").await.0, StatusCode::OK);
        live.own_agent(&member, &agent).await;

        let down = Fixture {
            state: operator_test_state(std::slice::from_ref(&live.operator))
                .await
                .expect("dead-Redis state"),
            operator: live.operator.clone(),
            owner: live.owner.clone(),
            community: live.community,
        };
        let (member_socket, _g1) = down.socket(&member);
        let (agent_socket, _g2) = down.socket(&agent);
        let (status, json) = down.write(&member, "remove").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert_eq!(json["code"], "revoke_incomplete");
        assert_eq!(live.role(&member).await, None);
        assert!(member_socket.cancellation_token().is_cancelled());
        assert!(agent_socket.cancellation_token().is_cancelled());

        // The row is already gone, so this retry runs the revoke alone.
        let (status, json) = down.write(&member, "remove").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert_eq!(json["code"], "revoke_incomplete");

        let (status, json) = live.write(&member, "remove").await;
        assert_eq!(
            (status, &json["changed"]),
            (StatusCode::OK, &Value::Bool(false)),
            "{json}"
        );
    }

    /// Keyset pages cover every member once, and an exact-multiple last page
    /// ends the walk.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn member_list_pages_by_pubkey() {
        let Some(f) = fixture().await else {
            return;
        };
        let mut expected = vec![f.owner.public_key().to_hex()];
        for _ in 0..5 {
            let keys = Keys::generate();
            assert_eq!(f.write(&keys, "add").await.0, StatusCode::OK);
            expected.push(keys.public_key().to_hex());
        }
        expected.sort();

        let (mut seen, mut cursor, mut pages) = (Vec::new(), String::new(), 0);
        loop {
            let (status, json) = f.list(&f.operator, &format!("&limit=2{cursor}")).await;
            assert_eq!(status, StatusCode::OK, "{json}");
            pages += 1;
            for member in json["members"].as_array().expect("members") {
                seen.push(member["pubkey"].as_str().expect("pubkey").to_owned());
            }
            match json["next_after"].as_str() {
                Some(next) => cursor = format!("&after={next}"),
                None => break,
            }
        }
        assert_eq!(seen, expected);
        assert_eq!(pages, 3);
    }
}
