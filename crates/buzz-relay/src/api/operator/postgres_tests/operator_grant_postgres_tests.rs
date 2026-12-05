mod postgres_tests {
    use super::super::*;
    use crate::config::{AdminAuth, AdminConfig};

    async fn update_staff(
        state: &Arc<AppState>,
        operator: &Keys,
        target: &Keys,
        role: Option<&str>,
    ) {
        let path = format!("/api/admin/v1/operators/{}", target.public_key().to_hex());
        let method = if role.is_some() { "PUT" } else { "DELETE" };
        let body = role.map(|role| serde_json::json!({ "role": role }).to_string());
        let auth = nip98_auth_header(
            operator,
            &format!("https://{INGRESS_HOST}{path}"),
            method,
            body.as_deref().map(str::as_bytes),
        );
        let response = operator_request_with_auth(state.clone(), method, &path, body, auth).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            read_json(response).await
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn staff_operator_can_manage_communities_until_revoked() {
        let operator = Keys::generate();
        let staff = Keys::generate();
        let owner = Keys::generate();
        let recipient = Keys::generate();
        let mut state = operator_test_state(std::slice::from_ref(&operator))
            .await
            .expect("test database");
        Arc::make_mut(
            &mut Arc::get_mut(&mut state)
                .expect("exclusive test state")
                .config,
        )
        .admin = Some(AdminConfig {
            host: INGRESS_HOST.to_owned(),
            auth: AdminAuth::Nip98,
            web_dir: None,
        });
        let host = format!("transfer-{}.example", Uuid::new_v4().simple());
        update_staff(&state, &operator, &staff, Some("moderator")).await;
        assert_eq!(
            provision_community(state.clone(), &staff, &host, &owner)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        update_staff(&state, &operator, &staff, Some("operator")).await;
        let response = provision_community(state.clone(), &staff, &host, &owner).await;
        assert_eq!(response.status(), StatusCode::OK);
        let community_id = read_json(response).await["community_id"]
            .as_str()
            .expect("community ID")
            .to_owned();
        let transfer = |from: &Keys, to: &Keys| {
            let body = serde_json::json!({
                "community_id": community_id,
                "expected_owner_pubkey": from.public_key().to_hex(),
                "new_owner_pubkey": to.public_key().to_hex(),
            });
            signed_operator_request(
                state.clone(),
                &staff,
                "POST",
                "/operator/communities/transfer",
                Some(body.to_string()),
            )
        };

        let list = format!(
            "/operator/communities?owner_pubkey={}",
            owner.public_key().to_hex()
        );
        let response = signed_operator_request(state.clone(), &staff, "GET", &list, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(read_json(response).await.to_string().contains(&host));
        let listener = signed_operator_request(
            state.clone(),
            &staff,
            "POST",
            "/operator/listener/pubkeys",
            Some("{}".into()),
        )
        .await;
        assert_eq!(listener.status(), StatusCode::FORBIDDEN);
        let response = transfer(&owner, &recipient).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_json(response).await["status"], "transferred");
        assert_snapshot_roles(
            &state,
            CommunityId::from_uuid(community_id.parse().expect("valid community ID")),
            &[
                (&recipient.public_key().to_hex(), "owner"),
                (&owner.public_key().to_hex(), "member"),
            ],
        )
        .await;
        let archive =
            serde_json::json!({"host": host, "owner_pubkey": recipient.public_key().to_hex()});
        // This fixture has no Redis. The archive commits and reports that
        // publication is pending, as it does for a configured operator.
        let response = signed_operator_request(
            state.clone(),
            &staff,
            "POST",
            "/operator/communities/archive",
            Some(archive.to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(read_json(response).await["status"], "archived");
        let deletion = owner_delete_body(&host, &recipient, Uuid::new_v4());
        assert_eq!(
            signed_operator_request(
                state.clone(),
                &staff,
                "POST",
                "/operator/communities/delete",
                Some(deletion)
            )
            .await
            .status(),
            StatusCode::ACCEPTED
        );

        update_staff(&state, &operator, &staff, None).await;
        assert_eq!(
            transfer(&recipient, &owner).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            signed_operator_request(state, &staff, "GET", &list, None)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn transfer_requires_an_explicit_grant_even_for_the_relay_owner() {
        let owner = Keys::generate();
        let mut state = operator_test_state(&[]).await.expect("test database");
        Arc::make_mut(
            &mut Arc::get_mut(&mut state)
                .expect("exclusive test state")
                .config,
        )
        .relay_owner_pubkey = Some(owner.public_key().to_hex());
        let response = signed_operator_request(
            state,
            &owner,
            "POST",
            "/operator/communities/transfer",
            Some("{}".into()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
