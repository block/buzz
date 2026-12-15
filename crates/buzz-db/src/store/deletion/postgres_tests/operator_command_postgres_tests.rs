mod postgres_tests {
    use super::super::*;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn operator_command_requests_refuse_writes_after_fencing_and_are_purged() {
        let (_, scratch) = scratch_desired_state_database("deletion_operator_commands").await;
        let db = Db::new(&DbConfig {
            database_url: scratch.url().to_owned(),
            ..DbConfig::default()
        })
        .await
        .expect("connect scratch database");
        let store = db.deletion_store();
        let (request, inventory) = inventoried_request(&db, &store).await;
        let scope = crate::Scope::Home(request.community_id);
        let id = Uuid::new_v4();
        let rename = crate::operator_commands::RenameChannel {
            channel_id: Uuid::new_v4(),
            expected_name: "old".into(),
            new_name: "new".into(),
        };
        assert!(db
            .propose_operator_rename(scope.clone(), id, "proposer", &rename)
            .await
            .expect("record proposal")
            .is_some());

        store
            .approve(request.id, "approver", None)
            .await
            .expect("approve");
        let claim = store
            .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim")
            .expect("won claim");
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        db.approve_operator_rename(scope, id, "approver", &rename)
            .await
            .expect_err("a fenced community admits no approval");

        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &inventory.storage)
            .await
            .expect("freeze destructive storage");
        store.mark_drained(&token).await.expect("drain");
        store
            .mark_bindings_removed(&token, serde_json::json!({"keys": 0}))
            .await
            .expect("bindings");
        let deleted = store.purge_postgres(&token).await.expect("purge postgres");
        assert_eq!(deleted.get("operator_command_requests"), Some(&1));
    }
}
