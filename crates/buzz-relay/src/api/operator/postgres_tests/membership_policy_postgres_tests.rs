mod postgres_tests {
    use super::super::*;

    const PATH: &str = "/operator/communities/membership-policy";

    async fn post(state: &Arc<AppState>, keys: &Keys, body: Value) -> axum::response::Response {
        signed_operator_request(state.clone(), keys, "POST", PATH, Some(body.to_string())).await
    }

    async fn code(response: axum::response::Response, status: StatusCode) -> Value {
        assert_eq!(response.status(), status);
        read_json(response).await["code"].clone()
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn membership_policy_routes_toggle_read_and_refuse() {
        let operator = Keys::generate();
        let owner = Keys::generate();
        let mut state = operator_test_state(std::slice::from_ref(&operator))
            .await
            .unwrap();
        let config = Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config);
        config.require_relay_membership = false;
        config.relay_private_key = None;
        let host = format!("members-{}.example", Uuid::new_v4().simple());
        assert_eq!(
            provision_community(state.clone(), &operator, &host, &owner)
                .await
                .status(),
            StatusCode::OK
        );
        let id = state
            .db
            .lookup_community_by_host(Scope::Fleet, &host)
            .await
            .unwrap()
            .unwrap()
            .id;
        let close = serde_json::json!({
            "community_id": id.as_uuid(), "expected_host": host, "require_relay_membership": true,
        });
        let read_path = format!("{PATH}?community_id={id}&expected_host={host}");

        // Callers that aren't operators, and malformed reads, are refused
        // before any query parsing.
        let stranger = Keys::generate();
        assert_eq!(
            post(&state, &stranger, close.clone()).await.status(),
            StatusCode::FORBIDDEN
        );
        for path in [read_path.clone(), format!("{PATH}?not_a_uuid=1")] {
            let response =
                signed_operator_request(state.clone(), &stranger, "GET", &path, None).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        }
        for path in [
            format!("{PATH}?not_a_uuid=1"),
            format!("{PATH}?community_id={}&expected_host={host}", Uuid::nil()),
        ] {
            let response =
                signed_operator_request(state.clone(), &operator, "GET", &path, None).await;
            assert_eq!(
                code(response, StatusCode::BAD_REQUEST).await,
                "invalid_request"
            );
        }

        // Closing needs a stable relay key.
        assert_eq!(
            code(
                post(&state, &operator, close.clone()).await,
                StatusCode::CONFLICT
            )
            .await,
            "relay_key_required"
        );
        Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config).relay_private_key =
            Some(Keys::generate().secret_key().to_secret_hex());

        // An unknown community is not found.
        let mut elsewhere = close.clone();
        elsewhere["community_id"] = serde_json::json!(Uuid::new_v4());
        assert_eq!(
            code(
                post(&state, &operator, elsewhere).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "community_not_found"
        );

        // A wrong host conflicts, even for the no-op reopen.
        for desired in [true, false] {
            let mut wrong_host = close.clone();
            wrong_host["expected_host"] =
                serde_json::json!(format!("other-{}.example", Uuid::new_v4().simple()));
            wrong_host["require_relay_membership"] = serde_json::json!(desired);
            assert_eq!(
                code(
                    post(&state, &operator, wrong_host).await,
                    StatusCode::CONFLICT
                )
                .await,
                "host_conflict"
            );
        }

        // Close, read back, retry, and reopen.
        for _ in 0..2 {
            let response = post(&state, &operator, close.clone()).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(read_json(response).await["require_relay_membership"], true);
        }
        let read = signed_operator_request(state.clone(), &operator, "GET", &read_path, None).await;
        assert_eq!(read.status(), StatusCode::OK);
        let read = read_json(read).await;
        assert_eq!(read["require_relay_membership"], true);
        assert_eq!(read["effective_require_relay_membership"], true);
        let mut open = close.clone();
        open["require_relay_membership"] = serde_json::json!(false);
        let response = post(&state, &operator, open).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_json(response).await["require_relay_membership"], false);

        // A community with no owner row can't be closed.
        sqlx::query("DELETE FROM relay_members WHERE community_id = $1 AND role = 'owner'")
            .bind(id.as_uuid())
            .execute(state.db.pool())
            .await
            .unwrap();
        assert_eq!(
            code(post(&state, &operator, close).await, StatusCode::CONFLICT).await,
            "owner_required"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn initial_members_only_needs_create_only_and_a_relay_key() {
        let operator = Keys::generate();
        let owner = Keys::generate();
        let mut state = operator_test_state(std::slice::from_ref(&operator))
            .await
            .unwrap();
        Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config).relay_private_key = None;
        let create = |host: &str, create_only: bool| {
            serde_json::json!({
                "host": host, "initial_owner_pubkey": owner.public_key().to_hex(),
                "create_only": create_only, "initial_require_relay_membership": true,
            })
            .to_string()
        };
        let host = format!("initial-{}.example", Uuid::new_v4().simple());
        let path = "/operator/communities";
        let response = signed_operator_request(
            state.clone(),
            &operator,
            "POST",
            path,
            Some(create(&host, false)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = signed_operator_request(
            state.clone(),
            &operator,
            "POST",
            path,
            Some(create(&host, true)),
        )
        .await;
        assert_eq!(
            code(response, StatusCode::CONFLICT).await,
            "relay_key_required"
        );
        Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config).relay_private_key =
            Some(Keys::generate().secret_key().to_secret_hex());
        let response = signed_operator_request(
            state.clone(),
            &operator,
            "POST",
            path,
            Some(create(&host, true)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_json(response).await["require_relay_membership"], true);
        let community = state
            .db
            .lookup_community_by_host(Scope::Fleet, &host)
            .await
            .unwrap()
            .unwrap();
        let policy = state
            .db
            .community_auth_policy(Scope::Home(community.id))
            .await
            .unwrap()
            .unwrap();
        assert!(policy.require_relay_membership);
    }
}
