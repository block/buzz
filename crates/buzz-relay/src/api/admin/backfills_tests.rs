//! The backfill admin routes through the production router
//! (`docs/data-backfills.md` conformance cases 9 and 10).

use std::num::NonZeroU32;
use std::sync::Arc;

use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
};
use buzz_db::backfill::{
    Backfill, BackfillId, BackfillTx, Batch, BatchProgress, BoxFuture, StepResult, Validation,
};
use nostr::Keys;
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

use super::super::auth::ADMIN_API_PREFIX;
use super::super::postgres_tests::{
    nip98_state_with_real_pool, test_operator_keys, TrackingReplayGuard,
};
use crate::backfill::{Catalog, Registration};
use crate::state::AppState;
use crate::test_support::database_url;

const PATH: &str = "/backfills";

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

/// NIP-98 credential for `method` on the admin path `path`, binding `body`.
fn credential(keys: &Keys, method: &str, path: &str, body: Option<&[u8]>) -> String {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine as _;
    use nostr::{EventBuilder, Kind, Tag};
    use sha2::{Digest, Sha256};

    let url = format!("https://admin.example{ADMIN_API_PREFIX}{path}");
    // A fresh nonce gives every call its own event ID, so the replay guard
    // never refuses a repeated request as a reused proof.
    let mut tags = vec![
        Tag::parse(["u", &url]).expect("u tag"),
        Tag::parse(["method", method]).expect("method tag"),
        Tag::parse(["nonce", &Uuid::new_v4().to_string()]).expect("nonce tag"),
    ];
    if let Some(body) = body {
        let hash = hex::encode(Sha256::digest(body));
        tags.push(Tag::parse(["payload", &hash]).expect("payload tag"));
    }
    let event = EventBuilder::new(Kind::HttpAuth, "")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign");
    format!(
        "Nostr {}",
        BASE64.encode(serde_json::to_string(&event).expect("serialize"))
    )
}

/// A signed admin request on the production router, whose access layer
/// writes the request's line.
async fn signed(
    state: &Arc<AppState>,
    keys: &Keys,
    method: &str,
    path: &str,
    body: Option<String>,
) -> (StatusCode, Value) {
    let auth = credential(keys, method, path, body.as_deref().map(str::as_bytes));
    let request = Request::builder()
        .method(method)
        .uri(format!("{ADMIN_API_PREFIX}{path}"))
        .header(header::HOST, "admin.example")
        .header(header::AUTHORIZATION, auth)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, Body::from))
        .expect("request");
    let response = crate::router::build_router(state.clone())
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("read response body");
    (
        status,
        serde_json::from_slice(&bytes).expect("response JSON"),
    )
}

async fn control(
    state: &Arc<AppState>,
    keys: &Keys,
    id: &BackfillId,
    action: &str,
    request_id: Uuid,
) -> (StatusCode, Value) {
    let body = serde_json::json!({ "requestId": request_id });
    let path = format!("{PATH}/{id}/{action}");
    signed(state, keys, "POST", &path, Some(body.to_string())).await
}

async fn audit_rows(state: &AppState, id: &BackfillId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM backfill_audit WHERE backfill_id = $1")
        .bind(id.as_str())
        .fetch_one(state.db.pool())
        .await
        .expect("count audit rows")
}

/// An admin state on the test database whose catalog has [`Three`] for
/// `id`, with a replay guard that refuses a reused NIP-98 proof.
async fn state_with(
    id: &BackfillId,
    configure: impl FnOnce(&mut crate::config::Config),
) -> Arc<AppState> {
    let pool = sqlx::PgPool::connect(&database_url())
        .await
        .expect("connect to test DB");
    let mut state = nip98_state_with_real_pool(pool).await;
    let inner = Arc::get_mut(&mut state).expect("unique state");
    let mut config = (*inner.config).clone();
    configure(&mut config);
    inner.config = Arc::new(config);
    inner.nip98_replay = Arc::new(TrackingReplayGuard::new());
    inner.backfills = Arc::new(
        Catalog::new(
            vec![Registration {
                definition: Arc::new(Three(id.clone())),
                automatic: false,
            }],
            false,
        )
        .expect("catalog"),
    );
    state
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_routes_read_control_and_audit() {
    let operator = test_operator_keys();
    let id = unique_id("test.api");
    let absent_from_build = unique_id("test.api.old");
    let state = state_with(&id, |_| {}).await;
    let store = state.db.backfill_store();
    for id in [&id, &absent_from_build] {
        store.register(id, "test").await.expect("register");
    }

    // Callers that aren't operators read nothing and change nothing: an
    // unrostered signer, and a rostered moderator.
    let stranger = Keys::generate();
    let moderator = Keys::generate();
    let moderator_path = format!("/operators/{}", moderator.public_key().to_hex());
    let grant = Some(r#"{"role":"moderator"}"#.to_owned());
    let (status, body) = signed(&state, &operator, "PUT", &moderator_path, grant).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let route = format!("{ADMIN_API_PREFIX}{PATH}/{{id}}/{{action}}");
    for caller in [&stranger, &moderator] {
        for path in [PATH.to_owned(), format!("{PATH}/{id}")] {
            let (status, _) = signed(&state, caller, "GET", &path, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
        for action in ["start", "pause", "validate"] {
            let request_id = Uuid::new_v4();
            let (guard, out) = crate::access::tests::capture_access_only(tracing::Level::INFO);
            let (status, _) = control(&state, caller, &id, action, request_id).await;
            drop(guard);
            assert_eq!(status, StatusCode::FORBIDDEN, "{action}");
            // The refusal's access line names the backfill and request.
            let lines = out.lines();
            let line = lines
                .iter()
                .find(|line| line["route"] == route.as_str() && line["status"] == 403)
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
    }
    let (status, body) = signed(&state, &operator, "DELETE", &moderator_path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(audit_rows(&state, &id).await, 0);

    // Reads.
    let (status, list) = signed(&state, &operator, "GET", PATH, None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let listed = list["backfills"]
        .as_array()
        .expect("backfills")
        .iter()
        .find(|row| row["id"] == id.as_str())
        .expect("listed")
        .clone();
    assert_eq!(listed["state"], "pending");
    assert_eq!(listed["inBuild"], true);
    assert_eq!(listed["gatesReadiness"], false);
    for (path, status, code) in [
        (
            format!("{PATH}/test.absent"),
            StatusCode::NOT_FOUND,
            "backfill_not_found",
        ),
        (
            format!("{PATH}/Not-Valid"),
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
    ] {
        let (got, body) = signed(&state, &operator, "GET", &path, None).await;
        assert_eq!(got, status, "{path}");
        assert_eq!(body["error"]["code"], code, "{path}");
    }

    // Start, then recover a lost response with the same request ID.
    let start = Uuid::new_v4();
    let (status, body) = control(&state, &operator, &id, "start", start).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["id"], &body["action"], &body["requestId"]),
        (
            &Value::from(id.as_str()),
            &Value::from("start"),
            &Value::from(start.to_string())
        )
    );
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
            &body["error"]["code"],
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
        (
            &body["error"]["code"],
            &body["outcome"],
            &body["backfill"]["state"]
        ),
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
            &body["backfill"]["diagnosticValidation"]["outcome"],
            &body["backfill"]["diagnosticValidation"]["requestId"]
        ),
        (&Value::from("success"), &Value::from(validate.to_string()))
    );
    let path = format!("{PATH}/{id}");
    let (status, body) = signed(&state, &operator, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["backfill"]["diagnosticValidation"]["outcome"],
        "success"
    );
    // The validation's started row and the reused attempt count too.
    assert_eq!(audit_rows(&state, &id).await, 6);

    // Unknown IDs, actions, and nil request IDs.
    let missing = BackfillId::new("test.absent").expect("valid id");
    let (status, body) = control(&state, &operator, &missing, "pause", Uuid::new_v4()).await;
    assert_eq!(
        (status, &body["error"]["code"], &body["outcome"]),
        (
            StatusCode::NOT_FOUND,
            &Value::from("backfill_not_found"),
            &Value::from("missing")
        )
    );
    for (action, request_id) in [("reset", Uuid::new_v4()), ("pause", Uuid::nil())] {
        let (status, body) = control(&state, &operator, &id, action, request_id).await;
        assert_eq!(
            (status, &body["error"]["code"]),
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
    assert_eq!(body["backfill"]["inBuild"], false);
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

/// The relay-owner fallback is an admin Operator, but backfill routes need
/// an explicit grant, as `/operator/*` management does: a roster grant on
/// the owner key, or an Operator the owner grants.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_owner_fallback_needs_an_explicit_operator_grant() {
    let owner = Keys::generate();
    let id = unique_id("test.api.owner");
    let state = state_with(&id, |config| {
        config.relay_operator_pubkeys.clear();
        config.relay_owner_pubkey = Some(owner.public_key().to_hex());
    })
    .await;
    state
        .db
        .backfill_store()
        .register(&id, "test")
        .await
        .expect("register");

    for path in [PATH.to_owned(), format!("{PATH}/{id}")] {
        let (status, body) = signed(&state, &owner, "GET", &path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
    }
    let (status, body) = control(&state, &owner, &id, "start", Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(audit_rows(&state, &id).await, 0);
    let path = format!("{PATH}/{id}");

    // A roster grant left on the owner key (for example after
    // RELAY_OPERATOR_PUBKEYS was emptied) admits the same signer. Staffing
    // can't write it, since it treats the fallback as config-backed.
    let owner_bytes = owner.public_key().to_bytes();
    state
        .db
        .upsert_relay_operator(
            buzz_db::Scope::Fleet,
            &owner_bytes,
            "operator",
            &owner_bytes,
            true,
        )
        .await
        .expect("seed owner roster grant");
    let (status, body) = signed(&state, &owner, "GET", &path, None).await;
    assert_eq!(
        (status, &body["backfill"]["state"]),
        (StatusCode::OK, &Value::from("pending")),
        "{body}"
    );
    let (status, body) = control(&state, &owner, &id, "start", Uuid::new_v4()).await;
    assert_eq!(
        (status, &body["outcome"]),
        (StatusCode::OK, &Value::from("applied")),
        "{body}"
    );

    // An Operator the fallback grants through staffing is admitted too.
    let granted = Keys::generate();
    let grant = Some(r#"{"role":"operator"}"#.to_owned());
    let granted_path = format!("/operators/{}", granted.public_key().to_hex());
    let (status, body) = signed(&state, &owner, "PUT", &granted_path, grant).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = signed(&state, &granted, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(audit_rows(&state, &id).await, 1);
}
