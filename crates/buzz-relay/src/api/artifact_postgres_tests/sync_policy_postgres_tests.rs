use super::*;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn incremental_resets_for_first_artifact_during_channel_transition() {
    let _guard = SERIAL.lock().await;
    for delete_channel in [false, true] {
        let f = fixture().await;
        let mut blocker = f.pool.begin().await.unwrap();
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        // The transition stamps the marker on the channel row it locks, so
        // hold that row to keep the transition uncommitted and unstamped.
        sqlx::query("SELECT id FROM channels WHERE community_id=$1 AND id=$2 FOR NO KEY UPDATE")
            .bind(f.community.as_uuid())
            .bind(f.home)
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        let pool = f.pool.clone();
        let community = f.community;
        let home = f.home;
        let owner = f.owner.public_key().to_bytes();
        let transition = tokio::spawn(async move {
            if delete_channel {
                assert!(
                    buzz_db::channel::soft_delete_channel(&pool, community, home)
                        .await
                        .unwrap()
                );
            } else {
                buzz_db::channel::update_channel(
                    &pool,
                    community,
                    home,
                    buzz_db::channel::ChannelUpdate {
                        visibility: Some("private".into()),
                        ..Default::default()
                    },
                    &owner,
                )
                .await
                .unwrap();
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                assert!(!transition.is_finished(), "an empty channel must still advance the recovery marker");
                let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND query LIKE 'SELECT visibility::text, archived_at%')")
                    .bind(blocker_pid).fetch_one(&f.pool).await.unwrap();
                if blocked { break; }
                tokio::task::yield_now().await;
            }
        }).await.expect("channel transition waits for the channel row");
        let id = Uuid::new_v4();
        let event = f.revision(id, "create", None);
        tokio::time::timeout(std::time::Duration::from_secs(2), accept(&f, &event))
            .await
            .expect("first artifact commits while the channel transition is uncommitted");
        let (status, first) = f
            .request_as(
                &f.peer,
                "/query",
                json!([{"artifact":"incremental","query":query()}]),
            )
            .await;
        assert!(status.is_success(), "{status}: {first}");
        assert_eq!(first["changes"][0]["event"]["id"], event.id.to_hex());
        blocker.commit().await.unwrap();
        transition.await.unwrap();
        let (status, next) = f
            .request_as(
                &f.peer,
                "/query",
                json!([{"artifact":"incremental","query":query(),"checkpoint":first["checkpoint"]}]),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(next["reason"], "policy_changed");
        assert!(!next.to_string().contains(&f.home.to_string()));
    }
}
