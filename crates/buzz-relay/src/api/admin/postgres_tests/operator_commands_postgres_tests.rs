mod postgres_tests {
    use super::super::*;
    use buzz_core::channel::OPERATOR_COMMAND_TAG;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use serde_json::{json, Value};

    async fn post(
        state: &Arc<crate::state::AppState>,
        keys: &Keys,
        path: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        direct_send(
            state,
            Some(keys),
            "admin.example",
            (path, body),
            (path, body),
        )
        .await
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn operator_rename_requires_exact_independent_approval_and_executes_once() {
        let (pool, community, host, mut state) = direct_fixture().await;
        let (audit_tx, mut audit_rx) = tokio::sync::mpsc::channel(8);
        Arc::get_mut(&mut state).unwrap().audit_tx = Some(audit_tx);
        let proposer = test_operator_keys();
        let approver = Keys::generate();
        state
            .db
            .control_plane()
            .upsert_relay_operator(
                &approver.public_key().to_bytes(),
                "operator",
                &proposer.public_key().to_bytes(),
                true,
            )
            .await
            .unwrap();
        let channel = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (community_id, id, name, channel_type, visibility, created_by)
         VALUES ($1, $2, 'old-name', 'stream', 'open', $3)",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(proposer.public_key().to_bytes().as_slice())
        .execute(&pool)
        .await
        .unwrap();

        let id = Uuid::new_v4();
        let path = |action| format!("/commands/{id}/{action}?communityHost={host}");
        let proposal = json!({
            "channel_id": channel,
            "expected_name": "old-name",
            "new_name": "new-name",
        });
        let (status, receipt) = post(&state, &proposer, &path("propose_rename"), &proposal).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert!(receipt["approved_by"].is_null());
        let timestamp = chrono::Utc::now().timestamp().unsigned_abs();
        let signed = |name, timestamp| {
            EventBuilder::new(Kind::Custom(9002), "")
                .tags([
                    Tag::parse(["h", &channel.to_string()]).unwrap(),
                    Tag::parse(["name", name]).unwrap(),
                    Tag::parse([OPERATOR_COMMAND_TAG, &id.to_string()]).unwrap(),
                ])
                .custom_created_at(nostr::Timestamp::from(timestamp))
                .sign_with_keys(&approver)
                .unwrap()
        };
        let event = signed("new-name", timestamp);
        assert_eq!(
            post(&state, &approver, &path("run_rename"), &json!(event))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post(&state, &proposer, &path("approve_rename"), &proposal)
                .await
                .0,
            StatusCode::CONFLICT
        );
        let mut changed = proposal.clone();
        changed["new_name"] = json!("different-name");
        assert_eq!(
            post(&state, &approver, &path("approve_rename"), &changed)
                .await
                .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            post(&state, &approver, &path("approve_rename"), &proposal)
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            post(
                &state,
                &approver,
                &path("run_rename"),
                &json!(signed("different-name", timestamp))
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );

        // A committed approval might outlive a direct channel update. It must
        // never overwrite a name the approver did not review.
        let change_name = |name| {
            sqlx::query("UPDATE channels SET name = $3 WHERE community_id = $1 AND id = $2")
                .bind(community.as_uuid())
                .bind(channel)
                .bind(name)
                .execute(&pool)
        };
        change_name("intervening-name").await.unwrap();
        assert_eq!(
            post(&state, &approver, &path("run_rename"), &json!(event))
                .await
                .0,
            StatusCode::CONFLICT
        );
        let scope = Scope::Home(community);
        let unused = state.db.operator_command(scope, id).await.unwrap().unwrap();
        assert!(unused.executed_event_id.is_none());
        assert!(state
            .db
            .get_event_by_id(Scope::Community(community), &event.id.to_bytes())
            .await
            .unwrap()
            .is_none());
        change_name("old-name").await.unwrap();

        let run = path("run_rename");
        let body = json!(event);
        let other_event = signed("new-name", timestamp + 1);
        let other_body = json!(other_event);
        let (one, two) = tokio::join!(
            post(&state, &approver, &run, &body),
            post(&state, &approver, &run, &other_body)
        );
        assert_eq!(one.0, StatusCode::OK, "{}", one.1);
        assert_eq!(two.0, StatusCode::OK, "{}", two.1);
        let winner = one.1["executed_event_id"].as_str().unwrap();
        assert_eq!(two.1["executed_event_id"], winner);

        let retry = post(&state, &approver, &run, &body).await;
        assert_eq!(retry.0, StatusCode::OK, "{}", retry.1);
        assert_eq!(retry.1["executed_event_id"], winner);

        let mut rename_audits = Vec::new();
        while let Ok(audit) = audit_rx.try_recv() {
            if audit.detail["event_kind"] == buzz_core::kind::KIND_NIP29_EDIT_METADATA {
                rename_audits.push(audit);
            }
        }
        assert_eq!(rename_audits.len(), 1, "one audit entry for kind 9002");
        let audit = &rename_audits[0];
        assert_eq!(audit.action, buzz_audit::AuditAction::EventCreated);
        assert_eq!(audit.community_id, community);
        assert_eq!(audit.object_id.as_deref(), Some(winner));
        let loser = if event.id.to_hex() == winner {
            other_event.id
        } else {
            event.id
        };
        assert!(state
            .db
            .get_event_by_id(Scope::Community(community), &loser.to_bytes())
            .await
            .unwrap()
            .is_none());
        let channel = state
            .db
            .get_channel(Scope::Channel(community, channel))
            .await
            .unwrap();
        assert_eq!(channel.name, "new-name");
    }
}
