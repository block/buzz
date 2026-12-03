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

    async fn fixture() -> Option<Fixture> {
        let operator = Keys::generate();
        let state = operator_test_state(std::slice::from_ref(&operator)).await?;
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
    #[ignore = "requires Postgres"]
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

    /// The operator removes admins but never the owner.
    /// Mutation: remove with admin authority → admin removal refused → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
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
    #[ignore = "requires Postgres"]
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
        let (status, json) = f.list(&f.owner, "").await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_operator"))
        );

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

    /// Keyset pages cover every member once, and an exact-multiple last page
    /// ends the walk.
    #[tokio::test]
    #[ignore = "requires Postgres"]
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
