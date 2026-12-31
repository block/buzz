//! The operator command API, the direct-route dual-control gate and the
//! service operator role through the production router. Each test owns a
//! scratch database: the signer mode is deployment-wide.

use std::num::NonZeroU32;
use std::sync::Arc;

use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
};
use buzz_db::backfill::{
    Backfill, BackfillId, BackfillTx, Batch, BatchProgress, BoxFuture, StepResult, Validation,
};
use buzz_db::Scope;
use nostr::{EventBuilder, Keys, Tag};
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

use crate::backfill::{Catalog, Registration};
use crate::handlers::operator_rename_postgres_tests::{grant_operator, set_signer_mode};
use crate::state::AppState;
use crate::test_support::{database_url, with_database, ScratchDatabase};

const ORIGIN: &str = "operator-ingress.example";
const ADMIN: &str = "admin.example";
const BACKFILL: &str = "test.commands.direct";
const BACKFILL_COMMAND: [&str; 2] = ["test.commands.mode1", "test.commands.mode2"];
/// A backfill whose bound capture never finishes.
const BACKFILL_SLOW: &str = "test.commands.slow";

struct Fresh;

impl buzz_auth::Nip98ReplayGuard for Fresh {
    fn try_mark_in_scope<'a>(
        &'a self,
        _scope: &'a str,
        _event_id: &'a nostr::EventId,
        _ttl_secs: u64,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>> + Send + 'a>,
    > {
        Box::pin(async { Ok(true) })
    }
}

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

/// [`Three`] whose bound capture never finishes, so a start times out.
struct Slow(Three);

/// Signalled each time a slow capture starts, holding the roster lock.
static CAPTURING: tokio::sync::Notify = tokio::sync::Notify::const_new();

impl Backfill for Slow {
    type Position = i64;
    fn id(&self) -> &BackfillId {
        self.0.id()
    }
    fn description(&self) -> &str {
        "never captures"
    }
    fn batch_limit(&self) -> NonZeroU32 {
        self.0.batch_limit()
    }
    fn capture_bound<'a>(
        &'a self,
        _tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<i64>>> {
        CAPTURING.notify_one();
        Box::pin(std::future::pending())
    }
    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, i64>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<i64>>> {
        self.0.run_batch(tx, batch)
    }
    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a i64>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        self.0.validate(tx, bound)
    }
}

/// A relay whose only config operator is `config_key`, with the admin host
/// and operator origin both enabled.
async fn relay(prefix: &str, config_key: &Keys) -> (Arc<AppState>, ScratchDatabase) {
    let scratch = ScratchDatabase::migrated(prefix).await;
    let url = with_database(&database_url(), scratch.name());
    let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
    config.database_url = url.clone();
    config.read_database_url = None;
    config.require_relay_membership = false;
    config.redis_url = "redis://127.0.0.1:1".to_string();
    config.relay_url = "wss://tenant.example".to_string();
    config.relay_operator_pubkeys = vec![config_key.public_key().to_hex()];
    config.relay_operator_api_origin = Some(format!("http://{ORIGIN}"));
    config.admin = Some(crate::config::AdminConfig {
        host: ADMIN.to_string(),
        auth: crate::config::AdminAuth::Nip98,
        web_dir: None,
    });
    let pool = sqlx::PgPool::connect(&url).await.expect("scratch pool");
    let mut state = (*crate::state::tests::build_test_state(config, pool).await).clone();
    state.nip98_replay = Arc::new(Fresh);
    let ids: Vec<BackfillId> = [BACKFILL, BACKFILL_SLOW]
        .into_iter()
        .chain(BACKFILL_COMMAND)
        .map(|id| BackfillId::new(id.to_owned()).unwrap())
        .collect();
    for id in &ids {
        state
            .db
            .backfill_store()
            .register(id, "test")
            .await
            .expect("register");
    }
    let registrations = ids
        .into_iter()
        .map(|id| Registration {
            definition: if id.as_str() == BACKFILL_SLOW {
                Arc::new(Slow(Three(id)))
            } else {
                Arc::new(Three(id))
            },
            automatic: false,
        })
        .collect();
    state.backfills = Arc::new(Catalog::new(registrations, false).expect("catalog"));
    (Arc::new(state), scratch)
}

fn credential(keys: &Keys, url: &str, method: &str, body: Option<&[u8]>) -> String {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    let mut tags = vec![
        Tag::parse(["u", url]).unwrap(),
        Tag::parse(["method", method]).unwrap(),
        Tag::parse(["nonce", &Uuid::new_v4().to_string()]).unwrap(),
    ];
    if let Some(body) = body {
        tags.push(Tag::parse(["payload", &hex::encode(Sha256::digest(body))]).unwrap());
    }
    let event = EventBuilder::new(nostr::Kind::HttpAuth, "")
        .tags(tags)
        .sign_with_keys(keys)
        .unwrap();
    format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_string(&event).unwrap())
    )
}

async fn send(
    state: &Arc<AppState>,
    host: &str,
    url: String,
    keys: &Keys,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    // NIP-98 binds a payload on every write, so writes always carry a body.
    let body = body
        .or_else(|| (method != "GET").then(|| json!({})))
        .map(|b| b.to_string());
    let auth = credential(keys, &url, method, body.as_deref().map(str::as_bytes));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, host)
        .header(header::AUTHORIZATION, auth)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, Body::from))
        .unwrap();
    let response = crate::router::build_router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A signed request on the operator origin.
async fn op(
    state: &Arc<AppState>,
    keys: &Keys,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let url = format!("http://{ORIGIN}{path}");
    send(state, ORIGIN, url, keys, method, path, body).await
}

/// A signed request on the admin host, `path` relative to the API prefix.
async fn admin(
    state: &Arc<AppState>,
    keys: &Keys,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let path = format!("/api/admin/v1{path}");
    let url = format!("https://{ADMIN}{path}");
    send(state, ADMIN, url, keys, method, &path, body).await
}

async fn propose(
    state: &Arc<AppState>,
    keys: &Keys,
    id: Uuid,
    kind: &str,
    intent: Value,
) -> (StatusCode, Value) {
    let body = json!({ "kind": kind, "intent": intent });
    op(
        state,
        keys,
        "POST",
        &format!("/operator/commands/{id}/propose"),
        Some(body),
    )
    .await
}

async fn approve(state: &Arc<AppState>, keys: &Keys, id: Uuid) -> (StatusCode, Value) {
    op(
        state,
        keys,
        "POST",
        &format!("/operator/commands/{id}/approve"),
        None,
    )
    .await
}

/// Execute `kind` under the current mode: one call in mode 1, propose then
/// approve by `b` in mode 2. Returns the executed command.
async fn run(
    state: &Arc<AppState>,
    mode: i16,
    a: &Keys,
    b: &Keys,
    kind: &str,
    intent: Value,
) -> Value {
    let id = Uuid::new_v4();
    let (status, command) = propose(state, a, id, kind, intent).await;
    assert_eq!(status, StatusCode::OK, "{kind}: {command}");
    if mode == 1 {
        assert_eq!(command["status"], "executed", "{kind}: {command}");
        return command;
    }
    assert_eq!(command["status"], "pending", "{kind}: {command}");
    assert_eq!(approve(state, a, id).await.1["code"], "same_signer");
    let (status, command) = approve(state, b, id).await;
    assert_eq!(status, StatusCode::OK, "{kind}: {command}");
    assert_eq!(command["status"], "executed", "{kind}: {command}");
    command
}

/// Three explicit operators: `a` from config, `b` and `c` on the roster.
async fn operators(state: &AppState) -> (Keys, Keys) {
    let (b, c) = (Keys::generate(), Keys::generate());
    grant_operator(state, &b).await;
    grant_operator(state, &c).await;
    (b, c)
}

/// Provision `host` create-only for `owner`; returns the community id.
async fn community(state: &Arc<AppState>, by: &Keys, owner: &Keys) -> (String, Uuid) {
    let host = format!("c{}.example", Uuid::new_v4().simple());
    let body = json!({
        "host": host, "initial_owner_pubkey": owner.public_key().to_hex(), "create_only": true,
    });
    let (status, json) = op(state, by, "POST", "/operator/communities", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let id = state
        .db
        .lookup_community_by_host(Scope::Fleet, &host)
        .await
        .unwrap()
        .unwrap()
        .id;
    (host, *id.as_uuid())
}

async fn owner_of(state: &AppState, community: Uuid) -> String {
    sqlx::query_scalar(
        "SELECT pubkey FROM relay_members WHERE community_id = $1 AND role = 'owner'",
    )
    .bind(community)
    .fetch_one(state.db.pool())
    .await
    .expect("owner")
}

async fn roster(state: &Arc<AppState>, keys: &Keys) -> String {
    admin(state, keys, "GET", "/operators", None)
        .await
        .1
        .to_string()
}

/// A 409 `dual_control_required` in the operator origin's flat envelope.
fn dual_control(response: &(StatusCode, Value)) {
    assert_eq!(response.0, StatusCode::CONFLICT, "{}", response.1);
    assert_eq!(
        response.1["code"], "dual_control_required",
        "{}",
        response.1
    );
    assert_eq!(response.1["error"], super::DUAL_CONTROL_REQUIRED);
}

/// A 409 `dual_control_required` in the admin host's nested envelope.
fn admin_dual_control(response: &(StatusCode, Value)) {
    assert_eq!(response.0, StatusCode::CONFLICT, "{}", response.1);
    let error = &response.1["error"];
    assert_eq!(error["code"], "dual_control_required", "{}", response.1);
    assert_eq!(error["message"], super::DUAL_CONTROL_REQUIRED);
    assert!(error["requestId"].is_string(), "{}", response.1);
}

/// Roster, backfill start, membership policy and ownership transfer: in mode
/// 1 the direct route works and a proposal executes at once; in mode 2 the
/// direct route answers `dual_control_required` and changes nothing, and a
/// proposal waits for a second operator. Mutation: drop the gate → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn operators_actions_run_in_both_modes_and_direct_routes_gate_in_mode_two() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_modes", &a).await;
    let (b, _c) = operators(&state).await;
    let owner = Keys::generate();
    for mode in [1, 2] {
        set_signer_mode(&state, mode).await;
        let target = Keys::generate().public_key().to_hex();
        let roster_path = format!("/operators/{target}");
        let put = admin(
            &state,
            &a,
            "PUT",
            &roster_path,
            Some(json!({"role": "moderator"})),
        )
        .await;
        let start = admin(
            &state,
            &a,
            "POST",
            &format!("/backfills/{BACKFILL}/start"),
            Some(json!({ "requestId": Uuid::new_v4() })),
        )
        .await;
        let (host, community_id) = community(&state, &a, &owner).await;
        let policy = json!({
            "community_id": community_id, "expected_host": host, "require_relay_membership": false,
        });
        let new_owner = Keys::generate();
        let transfer = json!({
            "community_id": community_id.to_string(),
            "new_owner_pubkey": new_owner.public_key().to_hex(),
            "expected_owner_pubkey": owner.public_key().to_hex(),
        });
        let path = "/operator/communities/membership-policy";
        let membership = op(&state, &a, "POST", path, Some(policy.clone())).await;
        let path = "/operator/communities/transfer";
        let moved = op(&state, &a, "POST", path, Some(transfer.clone())).await;
        let nip_fi = op(
            &state,
            &a,
            "POST",
            "/operator/communities/nip-fi-policy",
            Some(json!({})),
        )
        .await;
        let owner_now = owner_of(&state, community_id).await;
        if mode == 1 {
            assert_eq!(put.0, StatusCode::OK, "{}", put.1);
            assert_eq!(start.0, StatusCode::OK, "{}", start.1);
            assert_eq!(membership.0, StatusCode::OK, "{}", membership.1);
            assert_eq!(moved.0, StatusCode::OK, "{}", moved.1);
            assert_eq!(nip_fi.0, StatusCode::BAD_REQUEST, "{}", nip_fi.1);
            assert_eq!(owner_now, new_owner.public_key().to_hex());
            // Back to the original owner for the command below.
            let back = json!({
                "community_id": community_id.to_string(),
                "new_owner_pubkey": owner.public_key().to_hex(),
                "expected_owner_pubkey": new_owner.public_key().to_hex(),
            });
            let path = "/operator/communities/transfer";
            assert_eq!(
                op(&state, &a, "POST", path, Some(back)).await.0,
                StatusCode::OK
            );
            let path = format!("/backfills/{BACKFILL}/pause");
            let body = json!({ "requestId": Uuid::new_v4() });
            assert_eq!(
                admin(&state, &a, "POST", &path, Some(body)).await.0,
                StatusCode::OK
            );
        } else {
            for response in [&put, &start] {
                admin_dual_control(response);
            }
            for response in [&membership, &moved, &nip_fi] {
                dual_control(response);
            }
            assert_eq!(owner_now, owner.public_key().to_hex());
            let delete = admin(
                &state,
                &a,
                "DELETE",
                &format!("/operators/{}", b.public_key().to_hex()),
                None,
            )
            .await;
            admin_dual_control(&delete);
            // Single-policy routes keep working.
            let path = format!("/backfills/{BACKFILL}/pause");
            let body = json!({ "requestId": Uuid::new_v4() });
            let pause = admin(&state, &a, "POST", &path, Some(body)).await;
            assert_ne!(
                pause.1["error"]["code"], "dual_control_required",
                "{}",
                pause.1
            );
        }
        assert_eq!(roster(&state, &a).await.contains(&target), mode == 1);

        // The same actions through commands.
        let target = Keys::generate().public_key().to_hex();
        let upsert = run(
            &state,
            mode,
            &a,
            &b,
            "operator_upsert",
            json!({"pubkey": target, "role": "moderator"}),
        )
        .await;
        assert_eq!(upsert["receipt"]["effectiveRole"], "moderator");
        assert!(roster(&state, &a).await.contains(&target));
        let removed = run(
            &state,
            mode,
            &a,
            &b,
            "operator_remove",
            json!({"pubkey": target}),
        )
        .await;
        assert_eq!(removed["receipt"]["deleted"], target.as_str());
        assert!(!roster(&state, &a).await.contains(&target));
        let backfill = BACKFILL_COMMAND[usize::try_from(mode - 1).unwrap()];
        let started = run(
            &state,
            mode,
            &a,
            &b,
            "backfill_start",
            json!({ "id": backfill }),
        )
        .await;
        assert!(started["receipt"].is_object(), "{started}");
        let applied = run(&state, mode, &a, &b, "membership_policy", policy.clone()).await;
        assert!(applied["receipt"].is_object(), "{applied}");
        assert_eq!(applied["target_community"], json!(community_id));
        let moved = run(&state, mode, &a, &b, "community_transfer", transfer).await;
        assert_eq!(moved["target_community"], json!(community_id));
        let owner_now = owner_of(&state, community_id).await;
        assert_eq!(owner_now, new_owner.public_key().to_hex());
        set_signer_mode(&state, 1).await;
        let back = json!({
            "community_id": community_id.to_string(),
            "new_owner_pubkey": owner.public_key().to_hex(),
            "expected_owner_pubkey": new_owner.public_key().to_hex(),
        });
        let path = "/operator/communities/transfer";
        assert_eq!(
            op(&state, &a, "POST", path, Some(back)).await.0,
            StatusCode::OK
        );
    }
}

/// Legacy provisioning with an initial owner: in mode 2 it still creates a
/// new community with its first owner and re-converges the same owner, but
/// refuses to replace an owner (`dual_control_required`, nothing changes).
/// Mode 1 rotates as before.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn legacy_provisioning_refuses_only_owner_replacement_in_mode_two() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_legacy_provision", &a).await;
    let provision = |host: String, owner: String| {
        let state = state.clone();
        let a = a.clone();
        async move {
            let body = json!({ "host": host, "initial_owner_pubkey": owner });
            op(&state, &a, "POST", "/operator/communities", Some(body)).await
        }
    };
    let (owner, rival) = (
        Keys::generate().public_key().to_hex(),
        Keys::generate().public_key().to_hex(),
    );
    for mode in [1, 2] {
        set_signer_mode(&state, mode).await;
        let host = format!("legacy{}.example", Uuid::new_v4().simple());
        let (status, created) = provision(host.clone(), owner.clone()).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert_eq!(created["status"], "created", "{created}");
        let id: Uuid = created["community_id"].as_str().unwrap().parse().unwrap();
        assert_eq!(owner_of(&state, id).await, owner);
        let (status, same) = provision(host.clone(), owner.clone()).await;
        assert_eq!(status, StatusCode::OK, "{same}");
        assert_eq!(same["status"], "existed", "{same}");

        let rotated = provision(host.clone(), rival.clone()).await;
        if mode == 1 {
            assert_eq!(rotated.0, StatusCode::OK, "{}", rotated.1);
            assert_eq!(owner_of(&state, id).await, rival);
        } else {
            dual_control(&rotated);
            assert_eq!(owner_of(&state, id).await, owner);
        }
    }
}

/// A `nip_fi_policy` command applies the policy in mode 1 (one call) and
/// mode 2 (propose, then a second operator approves): the receipt keeps the
/// request's operation id and the proposing operator, whose operation
/// readback matches it, and the live readback shows the new generation.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip_fi_policy_command_applies_and_reads_back_in_both_modes() {
    const ISSUER: &str = "https://issuer.example/api/goose";
    let a = Keys::generate();
    let (mut state, _scratch) = relay("cmd_nip_fi", &a).await;
    let suffix = format!("{}.example", Uuid::new_v4().simple());
    let binding = buzz_auth::ProvisionBindingPolicy::parse(
        &json!({"host_suffix": suffix, "authorized_issuers": [ISSUER]}).to_string(),
        &json!([{ "issuer": ISSUER, "command_audiences": [format!("https://cmd.{suffix}")] }])
            .to_string(),
    )
    .expect("binding policy");
    let issuer = buzz_auth::IssuerPolicy::new(
        ISSUER.to_owned(),
        vec!["https://commands.example".into()],
        buzz_auth::TokenClass::DedicatedNipFi,
        buzz_auth::FreshnessClass::OfflineJwt,
        vec![jsonwebtoken::Algorithm::ES256],
        30,
        3600,
        None,
        buzz_auth::JwksSourceContract::new(format!("{ISSUER}/jwks"), 300, 86400).unwrap(),
    )
    .unwrap();
    let config = Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config);
    config.nip_fi_provision_binding = Some(binding);
    config.nip_fi.registry.insert(issuer);
    config.nip_fi.mode = buzz_auth::NipFiMode::Shadow;
    config.nip_fi_changes = true;
    let (b, _c) = operators(&state).await;
    let owner = Keys::generate();
    let host = format!("acme.{suffix}");
    let body = json!({
        "host": host, "initial_owner_pubkey": owner.public_key().to_hex(), "create_only": true,
    });
    let (status, created) = op(&state, &a, "POST", "/operator/communities", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let community_id = created["community_id"].as_str().unwrap().to_owned();
    let path = "/operator/communities/nip-fi-policy";

    let mut first = None;
    for (mode, generation, desired) in [(1, 1, true), (2, 2, false)] {
        set_signer_mode(&state, mode).await;
        let operation_id = Uuid::new_v4();
        let mut intent = json!({
            "operation_id": operation_id, "community_id": community_id,
            "expected_host": host, "actor_pubkey": owner.public_key().to_hex(),
            "expected_owner_pubkey": owner.public_key().to_hex(),
            "requires_nip_fi": desired, "expected_policy_generation": generation - 1,
            "expected_requires_nip_fi": !desired,
        });
        if desired {
            intent["expected_issuer"] = ISSUER.into();
        }
        let command = run(&state, mode, &a, &b, "nip_fi_policy", intent.clone()).await;
        let receipt = &command["receipt"]["receipt"];
        assert_eq!(receipt["operation_id"], json!(operation_id), "{command}");
        assert_eq!(receipt["operator_pubkey"], a.public_key().to_hex());
        assert_eq!(receipt["policy_generation"], generation);
        assert_eq!(receipt["requires_nip_fi"], desired);
        assert_eq!(command["target_community"], json!(community_id));

        let by_operation = format!("{path}?operation_id={operation_id}");
        let (status, readback) = op(&state, &a, "GET", &by_operation, None).await;
        assert_eq!(status, StatusCode::OK, "{readback}");
        assert_eq!(readback, command["receipt"]);
        let (status, other) = op(&state, &b, "GET", &by_operation, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{other}");

        let live = format!("{path}?community_id={community_id}&expected_host={host}");
        let (status, live) = op(&state, &a, "GET", &live, None).await;
        assert_eq!(status, StatusCode::OK, "{live}");
        assert_eq!(live["expected_policy_generation"], generation);
        assert_eq!(live["expected_requires_nip_fi"], desired);
        assert_eq!(receipt["current_policy_generation"], generation);
        first.get_or_insert((command["id"].clone(), intent));
    }

    // Replaying the first command returns its saved receipt as history and
    // the live state, which the second command has since moved on.
    let (id, intent) = first.unwrap();
    let id: Uuid = id.as_str().unwrap().parse().unwrap();
    let (status, replay) = propose(&state, &a, id, "nip_fi_policy", intent).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["receipt"]["receipt"]["current_policy_generation"], 1);
    assert_eq!(replay["receipt"]["receipt"]["requires_nip_fi"], true);
    assert_eq!(replay["live"]["receipt"]["current_policy_generation"], 2);
    assert_eq!(replay["live"]["receipt"]["current_requires_nip_fi"], false);
    assert_eq!(replay["live"]["effective_required"], false, "{replay}");
}

/// A live socket in `community` authenticated as a fresh non-member; its
/// token is cancelled when the relay drops it.
fn non_member_socket(state: &AppState, community: Uuid) -> tokio_util::sync::CancellationToken {
    let conn_id = Uuid::new_v4();
    let cancel = tokio_util::sync::CancellationToken::new();
    state.conn_manager.register(
        conn_id,
        tokio::sync::mpsc::channel(32).0,
        tokio::sync::mpsc::channel(4).0,
        tokio::sync::mpsc::channel(1).0,
        None,
        cancel.clone(),
        buzz_core::CommunityId::from_uuid(community),
        Arc::new(std::sync::atomic::AtomicU8::new(0)),
        Arc::new(tokio::sync::Mutex::new(Default::default())),
        3,
        crate::state::CommunityConnectionControl::new(tokio_util::sync::CancellationToken::new()),
    );
    let pubkey = Keys::generate().public_key().to_bytes().to_vec();
    state.conn_manager.set_authenticated_pubkey(conn_id, pubkey);
    cancel
}

/// Mark `id`'s members-only sweep outstanding, as a failed sweep leaves it.
async fn owe_sweep(state: &AppState, id: Uuid) {
    sqlx::query(
        "UPDATE operator_commands SET effects_pending = \
         '{\"effect\":\"membership_policy\",\"changed\":true}' WHERE id = $1",
    )
    .bind(id)
    .execute(state.db.pool())
    .await
    .expect("owe sweep");
}

/// Closing a community sweeps its non-members once and clears the effect. A
/// replay runs only an outstanding sweep, and only while the community is
/// still members-only: after a later reopen it disconnects nobody.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn membership_replay_runs_only_an_outstanding_current_sweep() {
    let a = Keys::generate();
    let (mut state, _scratch) = relay("cmd_membership_replay", &a).await;
    // Members-only communities need a stable relay key.
    Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config).relay_private_key =
        Some(Keys::generate().secret_key().to_secret_hex());
    let owner = Keys::generate();
    let (host, community_id) = community(&state, &a, &owner).await;
    let policy = |closed: bool| {
        json!({
            "community_id": community_id, "expected_host": host,
            "require_relay_membership": closed,
        })
    };

    let swept = non_member_socket(&state, community_id);
    let close = Uuid::new_v4();
    let (status, closed) = propose(&state, &a, close, "membership_policy", policy(true)).await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert!(swept.is_cancelled(), "closing drops the non-member");
    assert!(closed["effects_pending"].is_null(), "{closed}");

    // A completed sweep is not repeated by a replay.
    let kept = non_member_socket(&state, community_id);
    let (status, replay) = propose(&state, &a, close, "membership_policy", policy(true)).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert!(!kept.is_cancelled(), "a replay repeats no completed sweep");

    // An outstanding sweep runs on replay while the community is closed.
    owe_sweep(&state, close).await;
    propose(&state, &a, close, "membership_policy", policy(true)).await;
    assert!(kept.is_cancelled(), "the outstanding sweep runs");

    // After a reopen, the old close's outstanding sweep is superseded.
    owe_sweep(&state, close).await;
    let reopened = propose(
        &state,
        &a,
        Uuid::new_v4(),
        "membership_policy",
        policy(false),
    )
    .await;
    assert_eq!(reopened.0, StatusCode::OK, "{}", reopened.1);
    let current = non_member_socket(&state, community_id);
    let (status, replay) = propose(&state, &a, close, "membership_policy", policy(true)).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert!(
        !current.is_cancelled(),
        "a superseded close disconnects nobody"
    );
    assert!(replay["effects_pending"].is_null(), "{replay}");
    assert_eq!(replay["receipt"], closed["receipt"]);
}

/// The admin-host mount answers command refusals in the admin envelope;
/// the operator origin answers the same refusal flat.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn command_refusals_use_each_hosts_envelope() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_envelope", &a).await;
    let (b, _c) = operators(&state).await;
    set_signer_mode(&state, 2).await;
    let id = Uuid::new_v4();
    let intent = json!({"pubkey": Keys::generate().public_key().to_hex(), "role": "moderator"});
    let body = json!({ "kind": "operator_upsert", "intent": intent });
    let (status, proposed) = admin(
        &state,
        &a,
        "POST",
        &format!("/commands/{id}/propose"),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{proposed}");
    assert_eq!(proposed["status"], "pending");

    let path = format!("/commands/{id}/approve");
    let (status, nested) = admin(&state, &a, "POST", &path, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{nested}");
    let error = nested["error"].as_object().expect("nested error");
    assert_eq!(error["code"], "same_signer");
    assert!(error["message"].is_string() && error["requestId"].is_string());
    assert_eq!(nested.as_object().unwrap().len(), 1, "{nested}");

    let (status, flat) = approve(&state, &a, id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{flat}");
    assert_eq!(flat["code"], "same_signer");
    assert_eq!(flat["error"], error["message"]);

    let (status, unknown) = admin(
        &state,
        &b,
        "GET",
        &format!("/commands/{}", Uuid::new_v4()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(unknown["error"]["code"], "not_found", "{unknown}");
}

/// A retry with the same id replays the receipt and runs no completed
/// effect again; concurrent approvals execute once.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn retries_replay_and_concurrent_approvals_execute_once() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_replay", &a).await;
    let (b, c) = operators(&state).await;
    let owner = Keys::generate();
    let (host, community_id) = community(&state, &a, &owner).await;
    let intent = json!({
        "community_id": community_id, "expected_host": host, "require_relay_membership": false,
    });

    // Mode 1 lost response: the same id answers the same receipt.
    let id = Uuid::new_v4();
    let first = propose(&state, &a, id, "membership_policy", intent.clone()).await;
    assert_eq!(first.1["status"], "executed", "{}", first.1);
    let retry = propose(&state, &a, id, "membership_policy", intent.clone()).await;
    assert_eq!(retry.0, StatusCode::OK, "{}", retry.1);
    assert_eq!(retry.1["receipt"], first.1["receipt"]);
    assert_eq!(retry.1["executed_at"], first.1["executed_at"]);
    let reused = propose(
        &state,
        &a,
        id,
        "membership_policy",
        json!({
            "community_id": community_id, "expected_host": host, "require_relay_membership": true,
        }),
    )
    .await;
    assert_eq!(reused.0, StatusCode::CONFLICT);
    assert_eq!(reused.1["code"], "command_id_reused");

    // Mode 2 lost approval: the approver retries and gets the same receipt.
    set_signer_mode(&state, 2).await;
    let target = Keys::generate().public_key().to_hex();
    let upsert = json!({"pubkey": target, "role": "moderator"});
    let id = Uuid::new_v4();
    assert_eq!(
        propose(&state, &a, id, "operator_upsert", upsert.clone())
            .await
            .1["status"],
        "pending"
    );
    let (_, listed) = op(&state, &c, "GET", "/operator/commands?status=pending", None).await;
    assert!(listed.to_string().contains(&id.to_string()), "{listed}");
    let first = approve(&state, &b, id).await;
    assert_eq!(first.1["status"], "executed", "{}", first.1);
    let retry = approve(&state, &b, id).await;
    assert_eq!(retry.0, StatusCode::OK, "{}", retry.1);
    assert_eq!(retry.1["receipt"], first.1["receipt"]);
    let (status, got) = op(&state, &c, "GET", &format!("/operator/commands/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["receipt"], first.1["receipt"]);
    let cancel = op(
        &state,
        &c,
        "POST",
        &format!("/operator/commands/{id}/cancel"),
        None,
    )
    .await;
    assert_eq!(cancel.1["code"], "executed", "{}", cancel.1);

    // Concurrent approval by two operators: one executes, both see it.
    let target = Keys::generate().public_key().to_hex();
    let id = Uuid::new_v4();
    let intent = json!({"pubkey": target, "role": "moderator"});
    assert_eq!(
        propose(&state, &a, id, "operator_upsert", intent).await.1["status"],
        "pending"
    );
    let (left, right) = tokio::join!(approve(&state, &b, id), approve(&state, &c, id));
    for response in [&left, &right] {
        assert_eq!(response.0, StatusCode::OK, "{}", response.1);
        assert_eq!(response.1["status"], "executed");
    }
    assert_eq!(left.1["approved_by"], right.1["approved_by"]);
    assert_eq!(left.1["receipt"], right.1["receipt"]);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM operator_commands WHERE id = $1 AND executed_at IS NOT NULL",
    )
    .bind(id)
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(audits, 1);

    // Cancelled commands refuse approval.
    let id = Uuid::new_v4();
    let intent = json!({"pubkey": Keys::generate().public_key().to_hex(), "role": "moderator"});
    propose(&state, &a, id, "operator_upsert", intent).await;
    let cancel = op(
        &state,
        &c,
        "POST",
        &format!("/operator/commands/{id}/cancel"),
        None,
    )
    .await;
    assert_eq!(cancel.0, StatusCode::OK, "{}", cancel.1);
    assert_eq!(approve(&state, &b, id).await.1["code"], "cancelled");
    let missing = op(
        &state,
        &a,
        "GET",
        &format!("/operator/commands/{}", Uuid::new_v4()),
        None,
    )
    .await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
}

/// Raising the signer mode needs two explicit operators and no pending work.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn signer_mode_change_needs_quorum_and_quiet() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_signers", &a).await;
    let refused = propose(
        &state,
        &a,
        Uuid::new_v4(),
        "signer_mode",
        json!({"signers": 2}),
    )
    .await;
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    assert_eq!(refused.1["code"], "quorum");

    let (b, _c) = operators(&state).await;
    set_signer_mode(&state, 2).await;
    let pending = Uuid::new_v4();
    let intent = json!({"pubkey": Keys::generate().public_key().to_hex(), "role": "moderator"});
    propose(&state, &a, pending, "operator_upsert", intent).await;
    let id = Uuid::new_v4();
    assert_eq!(
        propose(&state, &a, id, "signer_mode", json!({"signers": 1}))
            .await
            .1["status"],
        "pending"
    );
    let noisy = approve(&state, &b, id).await;
    assert_eq!(noisy.0, StatusCode::CONFLICT, "{}", noisy.1);
    assert_eq!(noisy.1["code"], "not_quiet");
    let path = format!("/operator/commands/{pending}/cancel");
    assert_eq!(
        op(&state, &b, "POST", &path, Some(json!({}))).await.0,
        StatusCode::OK
    );
    let done = approve(&state, &b, id).await;
    assert_eq!(done.1["status"], "executed", "{}", done.1);
    assert_eq!(
        state
            .db
            .control_plane()
            .operator_signer_mode()
            .await
            .unwrap(),
        1
    );
}

/// A service operator makes every call its role covers, and nothing else:
/// member writes, roster changes and policy changes are refused.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn service_operator_makes_only_its_role_calls() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_service", &a).await;
    let service = Keys::generate();
    let pubkey = service.public_key().to_hex();
    let granted = propose(
        &state,
        &a,
        Uuid::new_v4(),
        "service_operator_grant",
        json!({"pubkey": pubkey}),
    )
    .await;
    assert_eq!(granted.1["receipt"]["granted"], true, "{}", granted.1);
    // A service operator is not listed in the legacy roster.
    let (_, roster) = admin(&state, &a, "GET", "/operators", None).await;
    assert!(!roster.to_string().contains(&pubkey), "{roster}");

    set_signer_mode(&state, 2).await;
    let owner = Keys::generate();
    let (host, community_id) = community(&state, &service, &owner).await;
    let owner_hex = owner.public_key().to_hex();
    let member = Keys::generate().public_key().to_hex();
    let new_owner = Keys::generate().public_key().to_hex();
    let ok: Vec<(&str, String, Option<Value>)> = vec![
        ("GET", format!("/operator/communities?owner_pubkey={owner_hex}"), None),
        ("GET", format!("/operator/communities/joined?member_pubkey={owner_hex}"), None),
        ("GET", format!("/operator/communities/availability?host={host}"), None),
        ("GET", format!("/operator/communities/membership-policy?community_id={community_id}&expected_host={host}"), None),
        ("POST", "/operator/communities/invites".into(), Some(json!({"community_id": community_id.to_string(), "actor_pubkey": owner_hex}))),
        ("GET", format!("/operator/communities/members?community_id={community_id}"), None),
        ("POST", "/operator/communities/transfer".into(), Some(json!({"community_id": community_id.to_string(), "new_owner_pubkey": new_owner, "expected_owner_pubkey": owner_hex}))),
        ("POST", "/operator/communities/transfer".into(), Some(json!({"community_id": community_id.to_string(), "new_owner_pubkey": owner_hex, "expected_owner_pubkey": new_owner}))),
        ("POST", "/operator/communities/archive".into(), Some(json!({"host": host, "owner_pubkey": owner_hex}))),
        ("POST", "/operator/communities/unarchive".into(), Some(json!({"host": host, "owner_pubkey": owner_hex}))),
        ("POST", "/operator/communities/archive".into(), Some(json!({"host": host, "owner_pubkey": owner_hex}))),
        ("POST", "/operator/communities/delete".into(), Some(json!({"host": host, "owner_pubkey": owner_hex, "request_id": Uuid::new_v4(), "acknowledgement_version": 1}))),
    ];
    for (method, path, body) in ok {
        let (status, json) = op(&state, &service, method, &path, body).await;
        // Archive commits and then answers 503 while connection propagation
        // waits on Redis, which this relay does not have.
        let propagating =
            status == StatusCode::SERVICE_UNAVAILABLE && json["propagation"] == "pending";
        assert!(
            status.is_success() || propagating,
            "{method} {path}: {status} {json}"
        );
    }

    let other = format!("o{}.example", Uuid::new_v4().simple());
    let forbidden: Vec<(&str, String, Option<Value>)> = vec![
        (
            "POST",
            "/operator/communities".into(),
            Some(json!({"host": other, "initial_owner_pubkey": owner_hex})),
        ),
        (
            "POST",
            "/operator/communities".into(),
            Some(json!({"host": other})),
        ),
        (
            "POST",
            "/operator/communities/membership-policy".into(),
            Some(
                json!({"community_id": community_id, "expected_host": host, "require_relay_membership": true}),
            ),
        ),
        (
            "POST",
            "/operator/communities/nip-fi-policy".into(),
            Some(json!({})),
        ),
        (
            "POST",
            "/operator/communities/members".into(),
            Some(
                json!({"community_id": community_id.to_string(), "pubkey": member, "action": "add"}),
            ),
        ),
        ("GET", "/operator/commands".into(), None),
        (
            "POST",
            format!("/operator/commands/{}/propose", Uuid::new_v4()),
            Some(
                json!({"kind": "operator_upsert", "intent": {"pubkey": member, "role": "operator"}}),
            ),
        ),
    ];
    for (method, path, body) in forbidden {
        let (status, json) = op(&state, &service, method, &path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {json}");
    }
    let id = Uuid::new_v4();
    propose(
        &state,
        &a,
        id,
        "operator_upsert",
        json!({"pubkey": member, "role": "moderator"}),
    )
    .await;
    assert_eq!(approve(&state, &service, id).await.0, StatusCode::FORBIDDEN);
    let path = format!("/operators/{member}");
    let put = admin(
        &state,
        &service,
        "PUT",
        &path,
        Some(json!({"role": "operator"})),
    )
    .await;
    assert_eq!(put.0, StatusCode::FORBIDDEN, "{}", put.1);
}

/// Insert a community deletion request at `stage` with `digest` frozen.
async fn community_request(state: &AppState, stage: &str, digest: &str, blocked: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO community_deletion_requests \
           (community_id, community_host, stage, requested_by, inventory_digest, \
            inventory_frozen_at, blocked_at, blocked_reason) \
         VALUES (gen_random_uuid(), 'gone.example', $1, 'op', decode($2, 'hex'), now(), \
                 CASE WHEN $3 THEN now() END, CASE WHEN $3 THEN 'held' END) \
         RETURNING id",
    )
    .bind(stage)
    .bind(digest)
    .bind(blocked)
    .fetch_one(state.db.pool())
    .await
    .expect("community request")
}

/// Insert a user deletion request for `target` at `status` with `digest`.
async fn user_request(state: &AppState, target: &str, status: &str, digest: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO entity_deletion_requests (target, status, requested_by, inventory_digest) \
         VALUES ($1, $2, 'op', $3) RETURNING id",
    )
    .bind(target)
    .bind(status)
    .bind(digest)
    .fetch_one(state.db.pool())
    .await
    .expect("user request")
}

/// A pending deletion approval names what it would delete only while its
/// request is still an unblocked `inventoried` original with the command's
/// exact digest; every other command, and every settled one, has `null`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn pending_deletion_approvals_name_only_their_exact_inventoried_target() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_deletion_target", &a).await;
    let (b, _c) = operators(&state).await;
    set_signer_mode(&state, 2).await;
    let (d1, d2) = ("1".repeat(64), "2".repeat(64));
    let user = Keys::generate().public_key().to_hex();
    let community = community_request(&state, "inventoried", &d1, false).await;
    let blocked = community_request(&state, "inventoried", &d1, true).await;
    let submitted = community_request(&state, "submitted", &d1, false).await;
    let original = user_request(&state, &user, "inventoried", &d1).await;
    let preview = user_request(&state, &format!("read-only:{user}"), "inventoried", &d1).await;
    let approved = user_request(&state, &user, "approved", &d1).await;
    let cases = [
        (
            "community_deletion_approve",
            community,
            &d1,
            json!({"community_host": "gone.example"}),
        ),
        // A second pending command for the same request and digest.
        (
            "community_deletion_approve",
            community,
            &d1,
            json!({"community_host": "gone.example"}),
        ),
        ("community_deletion_approve", community, &d2, Value::Null),
        (
            "community_deletion_approve",
            Uuid::new_v4(),
            &d1,
            Value::Null,
        ),
        ("community_deletion_approve", blocked, &d1, Value::Null),
        ("community_deletion_approve", submitted, &d1, Value::Null),
        ("community_deletion_approve", original, &d1, Value::Null),
        (
            "user_deletion_approve",
            original,
            &d1,
            json!({"pubkey": user}),
        ),
        ("user_deletion_approve", original, &d2, Value::Null),
        ("user_deletion_approve", preview, &d1, Value::Null),
        ("user_deletion_approve", approved, &d1, Value::Null),
    ];
    let mut ids = Vec::new();
    for (kind, request, digest, _) in &cases {
        let id = Uuid::new_v4();
        let intent = json!({"request_id": request, "inventory_digest": digest});
        let (status, command) = propose(&state, &a, id, kind, intent).await;
        assert_eq!(status, StatusCode::OK, "{command}");
        ids.push(id);
    }
    let (_, list) = op(&state, &a, "GET", "/operator/commands?status=pending", None).await;
    for ((kind, request, digest, expected), id) in cases.iter().zip(&ids) {
        let listed = list["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id.to_string())
            .unwrap();
        let (_, single) = op(&state, &a, "GET", &format!("/operator/commands/{id}"), None).await;
        let case = format!("{kind} {request} {digest}");
        for target in [&listed["target"], &single["target"]] {
            match expected.get("community_host") {
                Some(host) => {
                    assert_eq!(target["community_host"], *host, "{case}");
                    assert!(target["community_id"].is_string(), "{case}");
                }
                None => assert_eq!(target, expected, "{case}"),
            }
        }
    }
    // Settled: once cancelled, the matched command no longer names its target.
    let cancel = format!("/operator/commands/{}/cancel", ids[7]);
    let (status, settled) = op(&state, &b, "POST", &cancel, None).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["status"], "cancelled", "{settled}");
    assert_eq!(settled["target"], Value::Null, "{settled}");
    let (_, single) = op(
        &state,
        &a,
        "GET",
        &format!("/operator/commands/{}", ids[7]),
        None,
    )
    .await;
    assert_eq!(single["target"], Value::Null, "{single}");
}

/// With no configured operator keys, the relay owner is an operator by
/// fallback, so a roster operator can't also give that key the service role.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_owner_fallback_key_is_refused_the_service_role() {
    let (state, _scratch) = relay("cmd_service_owner", &Keys::generate()).await;
    let owner = Keys::generate();
    let mut fallback = (*state).clone();
    let config = Arc::make_mut(&mut fallback.config);
    config.relay_operator_pubkeys = Vec::new();
    config.relay_owner_pubkey = Some(owner.public_key().to_hex());
    let state = Arc::new(fallback);
    let (b, _c) = operators(&state).await;
    let (status, body) = propose(
        &state,
        &b,
        Uuid::new_v4(),
        "service_operator_grant",
        json!({"pubkey": owner.public_key().to_hex()}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "config_backed", "{body}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM service_operators")
        .fetch_one(state.db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

/// A `backfill_start` command whose capture times out executes with a
/// failed receipt and counts the attempt, as a direct start does, in both
/// modes (mode 2 resumes the approval it lost with the capture).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_timed_out_backfill_start_command_executes_with_its_failure_counted() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_backfill_timeout", &a).await;
    let (b, _c) = operators(&state).await;
    let id = BackfillId::new(BACKFILL_SLOW.to_owned()).unwrap();
    for (mode, attempts) in [(1, 1), (2, 2)] {
        set_signer_mode(&state, mode).await;
        let command = run(
            &state,
            mode,
            &a,
            &b,
            "backfill_start",
            json!({ "id": BACKFILL_SLOW }),
        )
        .await;
        let receipt = &command["receipt"];
        assert_eq!(receipt["outcome"], "failed", "{command}");
        assert_eq!(receipt["requestId"], command["id"], "{command}");
        assert!(
            receipt["detail"].as_str().unwrap().contains("time bound"),
            "{command}"
        );
        if mode == 2 {
            assert_eq!(command["approved_by"], b.public_key().to_hex(), "{command}");
        }
        let row = state.db.backfill_store().get(&id).await.unwrap().unwrap();
        assert_eq!(row.attempts, attempts, "{row:?}");
        assert!(row.last_error.unwrap().contains("time bound"));
    }
}

/// A refused `backfill_start` answers in each host's own envelope: flat
/// `{"error": message, "code": code}` on the operator origin, nested on the
/// admin host.
/// Mutation: build the flat body as `{"error": code, "message": ...}` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_backfill_start_uses_each_hosts_error_body() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_backfill_refused_body", &a).await;
    let body = json!({ "kind": "backfill_start", "intent": { "id": "test.commands.not-built" } });
    let path = format!("/operator/commands/{}/propose", Uuid::new_v4());
    let (status, flat) = op(&state, &a, "POST", &path, Some(body.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{flat}");
    assert_eq!(flat["code"], "backfill_not_in_build", "{flat}");
    assert!(
        flat["error"]
            .as_str()
            .is_some_and(|m| m.contains("no definition")),
        "{flat}"
    );
    assert_eq!(flat.as_object().unwrap().len(), 2, "{flat}");

    let path = format!("/commands/{}/propose", Uuid::new_v4());
    let (status, nested) = admin(&state, &a, "POST", &path, Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{nested}");
    let error = nested["error"].as_object().expect("nested error");
    assert_eq!(error["code"], "backfill_not_in_build", "{nested}");
    assert_eq!(error["message"], flat["error"], "{nested}");
}

/// A signer removed while a `backfill_start` capture times out no longer
/// counts: the resumed completion re-checks both signers, refuses, and rolls
/// back, leaving no attempt or audit row and a mode-2 command still pending.
/// The removed signer is database-only, since a config key stays eligible.
/// Mutation: skip the resumed check → the start executes → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_signer_removed_during_a_timed_out_start_refuses_it() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_backfill_timeout_removed", &a).await;
    let id = BackfillId::new(BACKFILL_SLOW.to_owned()).unwrap();
    for mode in [1, 2] {
        let (b, _c) = operators(&state).await;
        set_signer_mode(&state, mode).await;
        // Mode 1: `b` proposes alone. Mode 2: `a` proposes, `b` approves.
        let command = Uuid::new_v4();
        let intent = json!({ "id": BACKFILL_SLOW });
        let (proposer, signer) = if mode == 1 { (&b, &b) } else { (&a, &b) };
        if mode == 2 {
            let (status, body) =
                propose(&state, proposer, command, "backfill_start", intent.clone()).await;
            assert_eq!(body["status"], "pending", "{status}: {body}");
        }
        let call = {
            let (state, signer) = (state.clone(), signer.clone());
            tokio::spawn(async move {
                if mode == 1 {
                    propose(&state, &signer, command, "backfill_start", intent).await
                } else {
                    approve(&state, &signer, command).await
                }
            })
        };
        CAPTURING.notified().await;
        sqlx::query("DELETE FROM relay_operators WHERE pubkey = $1")
            .bind(signer.public_key().to_bytes().as_slice())
            .execute(state.db.pool())
            .await
            .expect("remove signer");
        let (status, body) = call.await.unwrap();
        let code = if mode == 1 {
            "proposer_ineligible"
        } else {
            "not_operator"
        };
        assert_eq!(body["code"], code, "mode {mode}: {status}: {body}");
        let stored = state
            .db
            .control_plane()
            .get_operator_command(command)
            .await
            .unwrap();
        if mode == 1 {
            assert!(stored.is_none(), "mode 1 rolls back the insertion");
        } else {
            let stored = stored.expect("mode 2 keeps the proposal");
            assert_eq!(
                stored.status(),
                buzz_db::operator_commands::CommandStatus::Pending
            );
            assert!(stored.approved_by.is_none(), "the approval rolled back");
        }
        let row = state.db.backfill_store().get(&id).await.unwrap().unwrap();
        assert_eq!(
            (row.attempts, row.retry_at, row.last_error),
            (0, None, None)
        );
        let audits: i64 =
            sqlx::query_scalar("SELECT count(*) FROM backfill_audit WHERE backfill_id = $1")
                .bind(BACKFILL_SLOW)
                .fetch_one(state.db.pool())
                .await
                .unwrap();
        assert_eq!(audits, 0, "mode {mode}");
    }
}

/// Run `host`'s community through the Postgres purge.
async fn purge(state: &AppState, host: &str) {
    state
        .db
        .deletion_store()
        .purge_postgres_for_test(host)
        .await
        .expect("purge community");
}

/// The stored target, intent and receipt of command `id`.
async fn stored(state: &AppState, id: Uuid) -> (Option<Uuid>, Value, Option<Value>) {
    sqlx::query_as("SELECT target_community, intent, receipt FROM operator_commands WHERE id = $1")
        .bind(id)
        .fetch_one(state.db.pool())
        .await
        .expect("read command")
}

/// A rename proposed with a non-canonical host (uppercase, trailing dot)
/// targets the community it renames in, so the community's purge severs it
/// and no channel name survives in the command. A host serving nothing is
/// refused at proposal. Mutation: propose with the raw host → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_non_canonical_rename_host_is_purged_with_its_community() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_rename_purge", &a).await;
    let owner = Keys::generate();
    let (host, community_id) = community(&state, &a, &owner).await;
    let tenant = buzz_core::tenant::TenantContext::resolved(
        buzz_core::CommunityId::from_uuid(community_id),
        &host,
    );
    let channel =
        crate::handlers::group_state_postgres_tests::create_channel(&state, &tenant, &owner, &[])
            .await;
    let old = state
        .db
        .get_channel(Scope::Channel(tenant.community(), channel))
        .await
        .expect("channel")
        .name;
    let h = channel.to_string();
    let rename = |raw_host: &str| {
        let event = EventBuilder::new(nostr::Kind::Custom(9002), "")
            .tags([
                Tag::parse(["h", h.as_str()]).unwrap(),
                Tag::parse(["name", "secret-new-name"]).unwrap(),
            ])
            .sign_with_keys(&a)
            .unwrap();
        json!({
            "kind": "channel_rename",
            "intent": {
                "community_host": raw_host, "channel_id": channel,
                "expected_name": old, "new_name": "secret-new-name",
            },
            "event": event,
        })
    };

    let (status, refused) = op(
        &state,
        &a,
        "POST",
        &format!("/operator/commands/{}/propose", Uuid::new_v4()),
        Some(rename("nobody.example")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["code"], "unknown_community_host");

    let id = Uuid::new_v4();
    let (status, executed) = op(
        &state,
        &a,
        "POST",
        &format!("/operator/commands/{id}/propose"),
        Some(rename(&format!("{}.", host.to_uppercase()))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{executed}");
    assert_eq!(executed["status"], "executed", "{executed}");
    assert_eq!(stored(&state, id).await.0, Some(community_id));

    purge(&state, &host).await;
    let (target, intent, receipt) = stored(&state, id).await;
    assert_eq!(target, None);
    let redacted = json!({"redacted": true});
    assert_eq!(intent, redacted);
    assert_eq!(receipt, Some(redacted));
}

/// A purge clears an executed command's outstanding effect: a replay
/// afterwards answers the redacted receipt instead of failing on the
/// community that no longer exists. Mutation: keep `effects_pending` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_replay_after_purge_answers_the_redacted_receipt() {
    let a = Keys::generate();
    let (mut state, _scratch) = relay("cmd_purge_replay", &a).await;
    Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config).relay_private_key =
        Some(Keys::generate().secret_key().to_secret_hex());
    let owner = Keys::generate();
    let (host, community_id) = community(&state, &a, &owner).await;
    let id = Uuid::new_v4();
    let intent = json!({
        "community_id": community_id, "expected_host": host,
        "require_relay_membership": true,
    });
    let (status, closed) = propose(&state, &a, id, "membership_policy", intent).await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    owe_sweep(&state, id).await;

    purge(&state, &host).await;
    let (status, replay) = approve(&state, &a, id).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["status"], "executed", "{replay}");
    assert_eq!(replay["receipt"], json!({"redacted": true}), "{replay}");
    assert!(replay["effects_pending"].is_null(), "{replay}");
}

/// A rename proposed against an archived community's host is refused at
/// proposal and records no command, even with two signers where an accepted
/// proposal would wait: the proposal resolves only served hosts.
/// Mutation: resolve with `lookup_community_by_host_for_management` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_rename_proposed_against_an_archived_community_is_refused() {
    let a = Keys::generate();
    let (state, _scratch) = relay("cmd_rename_archived", &a).await;
    // Two signers, so a proposal that got past validation would persist as
    // pending instead of executing and rolling back.
    set_signer_mode(&state, 2).await;
    let owner = Keys::generate();
    let (host, community_id) = community(&state, &a, &owner).await;
    let tenant = buzz_core::tenant::TenantContext::resolved(
        buzz_core::CommunityId::from_uuid(community_id),
        &host,
    );
    let channel =
        crate::handlers::group_state_postgres_tests::create_channel(&state, &tenant, &owner, &[])
            .await;
    let old = state
        .db
        .get_channel(Scope::Channel(tenant.community(), channel))
        .await
        .expect("channel")
        .name;
    state
        .db
        .archive_community_owned_by(
            Scope::Fleet,
            &host,
            &owner.public_key().to_hex(),
            &buzz_core::tenant::relay_url_authority(&state.config.relay_url),
        )
        .await
        .expect("archive community")
        .expect("owned community");
    let h = channel.to_string();
    let event = EventBuilder::new(nostr::Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", h.as_str()]).unwrap(),
            Tag::parse(["name", "renamed"]).unwrap(),
        ])
        .sign_with_keys(&a)
        .unwrap();

    let id = Uuid::new_v4();
    let (status, refused) = op(
        &state,
        &a,
        "POST",
        &format!("/operator/commands/{id}/propose"),
        Some(json!({
            "kind": "channel_rename",
            "intent": {
                "community_host": host, "channel_id": channel,
                "expected_name": old, "new_name": "renamed",
            },
            "event": event,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["code"], "unknown_community_host", "{refused}");
    let (rows,): (i64,) = sqlx::query_as("SELECT count(*) FROM operator_commands WHERE id = $1")
        .bind(id)
        .fetch_one(state.db.pool())
        .await
        .expect("count commands");
    assert_eq!(rows, 0, "no command is recorded");
}
