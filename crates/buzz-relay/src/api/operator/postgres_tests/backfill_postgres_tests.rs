//! The operator backfill routes through the production router
//! (`docs/data-backfills.md` conformance cases 9 and 10).

mod postgres_tests {
    use std::num::NonZeroU32;

    use buzz_db::backfill::{
        Backfill, BackfillId, BackfillTx, Batch, BatchProgress, BoxFuture, StepResult, Validation,
    };

    use super::super::*;
    use crate::backfill::{Catalog, Registration};

    const PATH: &str = "/operator/backfills";

    /// Covers positions `1..=3` without touching any table.
    struct Three(BackfillId);

    impl Backfill for Three {
        type Position = i64;

        fn id(&self) -> &BackfillId {
            &self.0
        }

        fn description(&self) -> &str {
            "count to three"
        }

        fn batch_limit(&self) -> NonZeroU32 {
            NonZeroU32::MIN
        }

        fn capture_bound<'a>(
            &'a self,
            _tx: &'a mut BackfillTx,
        ) -> BoxFuture<'a, StepResult<Option<i64>>> {
            Box::pin(async { Ok(Some(3)) })
        }

        fn run_batch<'a>(
            &'a self,
            _tx: &'a mut BackfillTx,
            batch: Batch<'a, i64>,
        ) -> BoxFuture<'a, StepResult<BatchProgress<i64>>> {
            Box::pin(async move {
                Ok(BatchProgress {
                    last: Some(batch.after.copied().unwrap_or(0) + 1),
                    items: 1,
                })
            })
        }

        fn validate<'a>(
            &'a self,
            _tx: &'a mut BackfillTx,
            _bound: Option<&'a i64>,
        ) -> BoxFuture<'a, StepResult<Validation>> {
            Box::pin(async { Ok(Validation::Holds) })
        }
    }

    fn unique_id(prefix: &str) -> BackfillId {
        BackfillId::new(format!("{prefix}.{}", Uuid::new_v4().simple())).expect("valid id")
    }

    async fn control(
        state: &Arc<AppState>,
        keys: &Keys,
        id: &BackfillId,
        action: &str,
        request_id: Uuid,
    ) -> (StatusCode, Value) {
        let body = serde_json::json!({ "id": id, "action": action, "request_id": request_id });
        let response =
            signed_operator_request(state.clone(), keys, "POST", PATH, Some(body.to_string()))
                .await;
        let status = response.status();
        (status, read_json(response).await)
    }

    async fn audit_rows(state: &AppState, id: &BackfillId) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM backfill_audit WHERE backfill_id = $1")
            .bind(id.as_str())
            .fetch_one(state.db.pool())
            .await
            .expect("count audit rows")
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn backfill_routes_read_control_and_audit() {
        let operator = Keys::generate();
        let mut state = operator_test_state(std::slice::from_ref(&operator))
            .await
            .expect("operator state");
        let id = unique_id("test.api");
        let absent_from_build = unique_id("test.api.old");
        let store = state.db.backfill_store();
        for id in [&id, &absent_from_build] {
            store.register(id, "test").await.expect("register");
        }
        Arc::get_mut(&mut state).expect("unique state").backfills = Arc::new(
            Catalog::new(
                vec![Registration {
                    definition: Arc::new(Three(id.clone())),
                    automatic: false,
                }],
                false,
            )
            .expect("catalog"),
        );

        // Callers that aren't operators read nothing and change nothing.
        let stranger = Keys::generate();
        for path in [PATH.to_owned(), format!("{PATH}?id={id}")] {
            let response =
                signed_operator_request(state.clone(), &stranger, "GET", &path, None).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        }
        for action in ["start", "pause", "validate"] {
            let request_id = Uuid::new_v4();
            let (guard, out) = crate::access::tests::capture_access_only(tracing::Level::INFO);
            let (status, _) = control(&state, &stranger, &id, action, request_id).await;
            drop(guard);
            assert_eq!(status, StatusCode::FORBIDDEN, "{action}");
            // The refusal's access line names the backfill and request.
            let lines = out.lines();
            let line = lines
                .iter()
                .find(|line| line["route"] == PATH && line["status"] == 403)
                .unwrap_or_else(|| panic!("refusal line: {lines:?}"));
            assert_eq!(
                (&line["backfill_id"], &line["backfill_request_id"]),
                (
                    &Value::from(id.as_str()),
                    &Value::from(request_id.to_string())
                ),
                "{line}"
            );
        }
        assert_eq!(audit_rows(&state, &id).await, 0);

        // Reads.
        let list = signed_operator_request(state.clone(), &operator, "GET", PATH, None).await;
        assert_eq!(list.status(), StatusCode::OK);
        let list = read_json(list).await;
        let listed = list["backfills"]
            .as_array()
            .expect("backfills")
            .iter()
            .find(|row| row["id"] == id.as_str())
            .expect("listed")
            .clone();
        assert_eq!(listed["state"], "pending");
        assert_eq!(listed["in_build"], true);
        assert_eq!(listed["gates_readiness"], false);
        for (path, status, code) in [
            (
                format!("{PATH}?id=test.absent"),
                StatusCode::NOT_FOUND,
                "backfill_not_found",
            ),
            (
                format!("{PATH}?id=Not-Valid"),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                format!("{PATH}?other=1"),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ] {
            let response =
                signed_operator_request(state.clone(), &operator, "GET", &path, None).await;
            assert_eq!(response.status(), status, "{path}");
            assert_eq!(read_json(response).await["code"], code, "{path}");
        }

        // Start, then recover a lost response with the same request ID.
        let start = Uuid::new_v4();
        let (status, body) = control(&state, &operator, &id, "start", start).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            (
                &body["outcome"],
                &body["replayed"],
                &body["backfill"]["state"]
            ),
            (
                &Value::from("applied"),
                &Value::from(false),
                &Value::from("running")
            )
        );
        let (status, body) = control(&state, &operator, &id, "start", start).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (&body["outcome"], &body["replayed"]),
            (&Value::from("applied"), &Value::from(true))
        );
        // Reusing it for another action is refused with the current row.
        let (status, body) = control(&state, &operator, &id, "pause", start).await;
        assert_eq!(
            (
                status,
                &body["code"],
                &body["outcome"],
                &body["backfill"]["state"]
            ),
            (
                StatusCode::CONFLICT,
                &Value::from("request_id_reused"),
                &Value::from("reused"),
                &Value::from("running")
            ),
            "{body}"
        );

        // Pause, then a conflicting retry returns the current row.
        let (status, body) = control(&state, &operator, &id, "pause", Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["backfill"]["state"], "paused");
        let (status, body) = control(&state, &operator, &id, "retry", Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            (&body["code"], &body["outcome"], &body["backfill"]["state"]),
            (
                &Value::from("backfill_conflict"),
                &Value::from("conflict"),
                &Value::from("paused")
            )
        );

        // Diagnostic validation is read from the audit and leaves the row.
        let validate = Uuid::new_v4();
        let (status, body) = control(&state, &operator, &id, "validate", validate).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "success");
        assert_eq!(body["backfill"]["state"], "paused");
        assert_eq!(body["backfill"]["validation"], Value::Null);
        assert_eq!(
            (
                &body["backfill"]["diagnostic_validation"]["outcome"],
                &body["backfill"]["diagnostic_validation"]["request_id"]
            ),
            (&Value::from("success"), &Value::from(validate.to_string()))
        );
        let path = format!("{PATH}?id={id}");
        let response = signed_operator_request(state.clone(), &operator, "GET", &path, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = read_json(response).await;
        assert_eq!(
            body["backfill"]["diagnostic_validation"]["outcome"],
            "success"
        );
        // The validation's started row and the reused attempt count too.
        assert_eq!(audit_rows(&state, &id).await, 6);

        // Unknown IDs, actions, and nil request IDs.
        let missing = BackfillId::new("test.absent").expect("valid id");
        let (status, body) = control(&state, &operator, &missing, "pause", Uuid::new_v4()).await;
        assert_eq!(
            (status, &body["code"], &body["outcome"]),
            (
                StatusCode::NOT_FOUND,
                &Value::from("backfill_not_found"),
                &Value::from("missing")
            )
        );
        for (action, request_id) in [("reset", Uuid::new_v4()), ("pause", Uuid::nil())] {
            let (status, body) = control(&state, &operator, &id, action, request_id).await;
            assert_eq!(
                (status, &body["code"]),
                (StatusCode::BAD_REQUEST, &Value::from("invalid_request")),
                "{action}"
            );
        }

        // A row this build has no definition for: start is refused and
        // validation reports current state, both audited.
        let (status, body) = control(
            &state,
            &operator,
            &absent_from_build,
            "start",
            Uuid::new_v4(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["backfill"]["in_build"], false);
        assert!(body["detail"]
            .as_str()
            .is_some_and(|d| d.contains("no definition")));
        let (status, body) = control(
            &state,
            &operator,
            &absent_from_build,
            "validate",
            Uuid::new_v4(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["outcome"], "current_state");
        assert_eq!(audit_rows(&state, &absent_from_build).await, 2);
    }
}
