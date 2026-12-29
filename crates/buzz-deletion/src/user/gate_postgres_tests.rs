//! Exercise the real deletion worker and its durable identity gate over HTTP.

use super::super::worker::{run, RunOptions};
use super::IdentityGateConfig;
use buzz_db::entity_deletion::{EntityDeletionStore, EntityInspection, EntityStage};
use buzz_db::Db;
use nostr::ToBech32;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

struct Fixture {
    db: Db,
    store: EntityDeletionStore,
    id: Uuid,
    pubkey: String,
    listener: TcpListener,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_skip_account(false).await
    }

    async fn with_skip_account(skip_account: bool) -> Self {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap();
        let db = Db::from_pool(sqlx::PgPool::connect(&url).await.unwrap());
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            db.migrate().await.unwrap();
        }
        let store = db.entity_deletion_store();
        let subject = nostr::Keys::generate().public_key();
        let request = db
            .user_deletion_store()
            .submit_with_account_option(
                &subject.to_bech32().unwrap(),
                "submitter",
                None,
                false,
                skip_account,
            )
            .await
            .unwrap();
        db.user_deletion_store()
            .approve(
                request.id,
                "approver",
                request.inventory_digest.as_deref().unwrap(),
            )
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self {
            db,
            store,
            id: request.id,
            pubkey: subject.to_hex(),
            listener,
        }
    }

    fn options(&self) -> RunOptions {
        let origin = format!("http://{}", self.listener.local_addr().unwrap());
        let identity = IdentityGateConfig::new(&format!("{origin}/adapter"), HTTP_TIMEOUT).unwrap();
        RunOptions {
            db: Db::from_pool(self.db.pool().clone()),
            row_ids: None,
            media: None,
            identity: Some(identity),
            cleanup_verified: false,
            delete: true,
            relay_pubkey: Some(nostr::Keys::generate().public_key().to_hex()),
            batch_size: 100,
            max_items: 1_000_000,
            next_step: false,
        }
    }

    async fn run(&self, worker: &str, options: &RunOptions) -> anyhow::Result<i32> {
        timeout(
            Duration::from_secs(15),
            run(
                &self.store,
                self.id,
                worker,
                options,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("identity gate run exceeded its test deadline")
    }

    async fn inspect(&self) -> EntityInspection {
        self.store.inspect(self.id).await.unwrap()
    }

    fn subject(&self) -> Value {
        json!({"request_id": self.id, "pubkey": self.pubkey})
    }

    async fn accept_post(&self, path: &str, expected_body: &Value) -> TcpStream {
        let mut stream = self.accept().await;
        assert_post(&mut stream, path, expected_body).await;
        stream
    }

    async fn accept(&self) -> TcpStream {
        let (stream, _) = timeout(HTTP_TIMEOUT, self.listener.accept())
            .await
            .expect("expected HTTP operation did not arrive")
            .unwrap();
        stream
    }

    async fn assert_no_more_http(&self) {
        assert!(timeout(Duration::from_millis(100), self.listener.accept())
            .await
            .is_err());
    }
}

async fn assert_post(stream: &mut TcpStream, path: &str, expected_body: &Value) {
    timeout(HTTP_TIMEOUT, async {
        let mut request = BufReader::new(stream).take(16 * 1024);
        let mut line = String::new();
        request.read_line(&mut line).await.unwrap();
        assert_eq!(line.trim_end(), format!("POST {path} HTTP/1.1"));
        let mut length = None;
        let mut authorization = None;
        loop {
            line.clear();
            assert_ne!(request.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
            if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_owned());
            }
        }
        assert!(
            authorization.is_none(),
            "worker must use transport identity"
        );
        let length = length.unwrap();
        assert!(length <= 16 * 1024);
        let mut body = vec![0; length];
        request.read_exact(&mut body).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            *expected_body
        );
    })
    .await
    .expect("HTTP request was incomplete");
}

async fn respond(stream: TcpStream, body: &Value) {
    respond_with_status(stream, "200 OK", body).await;
}

async fn respond_with_status(mut stream: TcpStream, status: &str, body: &Value) {
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

fn receipt(subject: &Value) -> Value {
    let mut receipt = subject.clone();
    receipt["identity_blocked"] = json!(true);
    receipt["identity_revoked"] = json!(true);
    receipt["revoked_at"] = json!("2026-11-18T23:00:00Z");
    receipt["message"] = json!("Blocked example login");
    receipt["blocked_login"] = json!({"provider": "example", "subject": "example-login"});
    receipt
}

fn only_current_gate(inspection: &EntityInspection) -> &EntityStage {
    let [stage] = inspection.stage_history.as_slice() else {
        panic!(
            "expected only a gate stage, got {:?}",
            inspection.stage_history
        );
    };
    assert_eq!(stage.stage, "gate_user");
    assert!(stage.is_current);
    assert!(stage.target_community_id.is_none());
    assert!(stage.finished_at.is_none());
    assert!(stage.metadata_json.get("result").is_none());
    assert!(stage.metadata_json.get("transition").is_none());
    stage
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn confirmed_revocation_advances_to_drain_without_repeating_http() {
    let f = Fixture::new().await;
    let mut options = f.options();
    options.next_step = true;
    let receipt = receipt(&f.subject());
    let (result, ()) = tokio::join!(f.run("worker-a", &options), async {
        let revoke = f
            .accept_post("/adapter/v1/identity/block-access", &f.subject())
            .await;
        let saved = f.inspect().await;
        assert_eq!(
            only_current_gate(&saved).metadata_json["waiting"]["reason"],
            "inspect_block_outcome"
        );
        respond(revoke, &receipt).await;
    });
    assert_eq!(result.unwrap(), 0);
    let saved = f.inspect().await;
    let gate = &saved.stage_history[0];
    assert_eq!(gate.status, "completed");
    let saved_receipt = &gate.metadata_json["result"]["identity_receipt"];
    assert_eq!(saved_receipt["pubkey"], f.pubkey);
    assert_eq!(saved_receipt["identity_blocked"], true);
    assert!(saved_receipt.get("blocked_login").is_none());
    assert_eq!(saved.stage_history[1].stage, "wait_for_draining");
    options.identity = None;
    assert_eq!(f.run("worker-b", &options).await.unwrap(), 0);
    assert_eq!(f.inspect().await.stage_history[2].stage, "purge_media");
    // Replay validates the receipt before it can resume cleanup.
    sqlx::query(
        r#"UPDATE entity_deletion_stage_history SET metadata_json = jsonb_set(metadata_json,
        '{result,identity_receipt,pubkey}', '"wrong-key"') WHERE id = $1"#,
    )
    .bind(gate.id)
    .execute(f.db.pool())
    .await
    .unwrap();
    assert!(f
        .run("worker-c", &options)
        .await
        .unwrap_err()
        .to_string()
        .contains("invalid saved identity revocation receipt"));
    f.assert_no_more_http().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn lost_revocation_response_requires_inspection_after_restart() {
    let f = Fixture::new().await;
    let options = f.options();
    let (result, ()) = tokio::join!(f.run("worker-a", &options), async {
        let stream = f
            .accept_post("/adapter/v1/identity/block-access", &f.subject())
            .await;
        // The server can have acted even though its response is lost.
        drop(stream);
    });
    assert!(result.is_err());
    let failed = f.inspect().await;
    assert_eq!(
        only_current_gate(&failed).metadata_json["waiting"]["reason"],
        "inspect_block_outcome"
    );
    assert!(f
        .run("worker-b", &options)
        .await
        .unwrap_err()
        .to_string()
        .contains("inspect the previous block outcome"));
    f.assert_no_more_http().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unconfirmed_revocation_stays_on_the_gate_without_saving_a_receipt() {
    for (case, status, changed_field) in [
        (
            "false flag",
            "200 OK",
            Some(("identity_revoked", json!(false))),
        ),
        (
            "wrong public key",
            "200 OK",
            Some(("pubkey", json!("different-key"))),
        ),
        (
            "wrong request",
            "200 OK",
            Some(("request_id", json!(Uuid::new_v4()))),
        ),
        (
            "invalid timestamp",
            "200 OK",
            Some(("revoked_at", json!("not-a-timestamp"))),
        ),
        (
            "missing timestamp",
            "200 OK",
            Some(("revoked_at", Value::Null)),
        ),
        (
            "legacy receipt",
            "200 OK",
            Some(("identity_blocked", Value::Null)),
        ),
        ("accepted only", "202 Accepted", None),
        ("mesh denied", "403 Forbidden", None),
    ] {
        let f = Fixture::new().await;
        let options = f.options();
        let mut invalid = receipt(&f.subject());
        if let Some((field, value)) = changed_field {
            invalid[field] = value;
        }
        let (result, ()) = tokio::join!(f.run("worker-a", &options), async {
            let revoke = f
                .accept_post("/adapter/v1/identity/block-access", &f.subject())
                .await;
            respond_with_status(revoke, status, &invalid).await;
        });
        assert!(result.is_err(), "{case} reported a confirmed revocation");
        let failed = f.inspect().await;
        assert_eq!(failed.request.status, "running", "{case}");
        assert!(failed.execution.lease_owner.is_none(), "{case}");
        let stage = only_current_gate(&failed);
        assert_eq!(stage.status, "running", "{case}");
        assert_eq!(
            stage.metadata_json["waiting"]["reason"], "inspect_block_outcome",
            "{case}"
        );
        f.assert_no_more_http().await;
    }
}

async fn at_final_stage() -> Fixture {
    let f = Fixture::new().await;
    let mut options = f.options();
    options.next_step = true;
    let (result, ()) = tokio::join!(f.run("block", &options), async {
        let stream = f
            .accept_post("/adapter/v1/identity/block-access", &f.subject())
            .await;
        respond(stream, &receipt(&f.subject())).await;
    });
    assert_eq!(result.unwrap(), 0);
    advance_cleanup_fixture(&f).await;
    f
}

async fn advance_cleanup_fixture(f: &Fixture) {
    use crate::user::transition::UserDeletionTransition;
    use buzz_db::entity_deletion::NextStage;
    // Supply completed predecessors to isolate the final stage from unfinished cleanup handlers.
    let lease = f
        .store
        .claim(f.id, "fixture", crate::DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .unwrap();
    let transitions = UserDeletionTransition::new(&f.store);
    let mut previous = None;
    for name in ["wait_for_draining", "purge_media", "purge_global"] {
        let NextStage::Stage(row) = transitions.get_next_stage(&lease, previous).await.unwrap()
        else {
            panic!("missing {name}")
        };
        assert_eq!(row.stage, name);
        f.store.start_stage(&lease, row.id).await.unwrap();
        f.store
            .save_stage_success(&lease, row.id, json!({"drained":true}))
            .await
            .unwrap();
        previous = Some(row.id);
    }
    let NextStage::Stage(row) = transitions.get_next_stage(&lease, previous).await.unwrap() else {
        panic!("missing final stage")
    };
    assert_eq!(row.stage, "delete_account");
    assert_eq!(row.target_community_id, None);
    assert!(f.store.release(&lease).await.unwrap());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn final_deletion_requires_a_matching_confirmation() {
    for case in [
        "lost",
        "unavailable",
        "conflict",
        "wrong_target",
        "wrong_request",
        "unconfirmed",
        "success",
        "absent",
        "route_404",
        "wrong_404_target",
    ] {
        let f = at_final_stage().await;
        let mut options = f.options();
        assert_eq!(f.run("waiting", &options).await.unwrap(), 3);
        f.assert_no_more_http().await;
        options.cleanup_verified = true;
        options.next_step = matches!(case, "success" | "absent");
        let (result, ()) = tokio::join!(f.run("delete", &options), async {
            let stream = f
                .accept_post("/adapter/v1/identity/delete-account", &f.subject())
                .await;
            let mut reply = f.subject();
            reply["account_deleted"] = json!(true);
            match case {
                "absent" | "route_404" | "wrong_404_target" => {
                    let mut body = f.subject();
                    body["error"] = json!("account_not_found");
                    if case == "wrong_404_target" {
                        body["pubkey"] = json!("wrong");
                    }
                    if case == "route_404" {
                        body = json!({"error":"not_found"});
                    }
                    return respond_with_status(stream, "404 Not Found", &body).await;
                }
                "lost" => return drop(stream),
                "unavailable" => {
                    return respond_with_status(stream, "503 Service Unavailable", &json!({})).await
                }
                "conflict" => return respond_with_status(stream, "409 Conflict", &json!({})).await,
                "wrong_target" => reply["pubkey"] = json!("wrong"),
                "wrong_request" => reply["request_id"] = json!(Uuid::new_v4()),
                "unconfirmed" => reply["account_deleted"] = json!(false),
                _ => {}
            }
            respond(stream, &reply).await;
        });
        if options.next_step {
            assert_eq!(result.unwrap(), 0);
            let saved = f.inspect().await;
            if case == "absent" {
                let final_stage = saved
                    .stage_history
                    .iter()
                    .find(|row| row.stage == "delete_account")
                    .unwrap();
                assert_eq!(final_stage.metadata_json["result"], super::account_absent());
            }
            assert!(saved
                .stage_history
                .iter()
                .any(|row| row.stage == "wait_for_completion" && row.is_current));
            assert_eq!(f.run("again", &options).await.unwrap(), 0);
            assert_eq!(f.inspect().await.request.status, "completed");
        } else {
            assert!(result.is_err());
            let saved = f.inspect().await;
            let stage = saved
                .stage_history
                .iter()
                .find(|row| row.is_current)
                .unwrap();
            assert_eq!(stage.stage, "delete_account");
            assert_eq!(stage.status, "failed");
            assert!(stage.last_error.is_some());
            assert!(stage.metadata_json.get("result").is_none());
            assert_ne!(
                stage.metadata_json["waiting"]["reason"],
                "inspect_account_deletion_outcome"
            );
            assert_eq!(saved.request.status, "retry_wait");
            assert!(saved.execution.next_attempt_at.is_some());
            assert!(saved.execution.lease_owner.is_none());
            assert!(f.run("too-early", &options).await.is_err());
            if matches!(case, "lost" | "unavailable") {
                sqlx::query(
                    "UPDATE entity_deletion_requests SET next_attempt_at = now() WHERE id = $1",
                )
                .bind(f.id)
                .execute(f.db.pool())
                .await
                .unwrap();
                if case == "unavailable" {
                    options.cleanup_verified = false;
                    assert_eq!(f.run("unverified", &options).await.unwrap(), 3);
                    f.assert_no_more_http().await;
                    options.cleanup_verified = true;
                }
                finish_final_deletion(&f, &options, case == "lost").await;
            }
        }
        f.assert_no_more_http().await;
    }
}

async fn finish_final_deletion(f: &Fixture, options: &RunOptions, already_absent: bool) {
    let (result, ()) = tokio::join!(f.run("retry", options), async {
        let stream = f
            .accept_post("/adapter/v1/identity/delete-account", &f.subject())
            .await;
        let mut body = f.subject();
        if already_absent {
            body["error"] = json!("account_not_found");
            respond_with_status(stream, "404 Not Found", &body).await;
        } else {
            body["account_deleted"] = json!(true);
            respond(stream, &body).await;
        }
    });
    assert_eq!(result.unwrap(), 0);
    let saved = f.inspect().await;
    assert_eq!(saved.request.status, "completed");
    let stage = saved
        .stage_history
        .iter()
        .find(|row| row.stage == "delete_account")
        .unwrap();
    assert_eq!(stage.status, "completed");
    assert!(stage.metadata_json.get("waiting").is_none());
    if already_absent {
        assert_eq!(stage.metadata_json["result"], super::account_absent());
    } else {
        let mut receipt = f.subject();
        receipt["account_deleted"] = json!(true);
        assert_eq!(stage.metadata_json["result"]["deletion_receipt"], receipt);
    }
    assert_eq!(f.run("completed", options).await.unwrap(), 0);
    f.assert_no_more_http().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verified_retry_resumes_an_interrupted_final_deletion() {
    for waiting in [
        Some(json!({"reason":"inspect_account_deletion_outcome"})),
        None,
    ] {
        let f = at_final_stage().await;
        let lease = f
            .store
            .claim(f.id, "interrupted", Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        let stage = f
            .inspect()
            .await
            .stage_history
            .into_iter()
            .find(|s| s.is_current)
            .unwrap();
        assert_eq!(stage.stage, "delete_account");
        f.store
            .start_stage_with_waiting(&lease, stage.id, waiting)
            .await
            .unwrap();
        f.store.release(&lease).await.unwrap();
        let mut options = f.options();
        options.cleanup_verified = true;
        finish_final_deletion(&f, &options, true).await;
    }
}

#[test]
fn deletion_routes_keep_the_adapter_base_path() {
    for (base, prefix) in [
        ("https://identity.example.org", ""),
        (
            "https://identity.example.org/teams/adapter",
            "/teams/adapter",
        ),
        (
            "https://identity.example.org/teams/adapter/",
            "/teams/adapter",
        ),
    ] {
        let config = IdentityGateConfig::new(base, HTTP_TIMEOUT).unwrap();
        let body = serde_json::json!({});
        let block = config.prepare_block(&body).unwrap();
        let delete = config.prepare_delete_account(&body).unwrap();
        assert_eq!(
            block.url().as_str(),
            format!("https://identity.example.org{prefix}/v1/identity/block-access")
        );
        assert_eq!(
            delete.url().as_str(),
            format!("https://identity.example.org{prefix}/v1/identity/delete-account")
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn final_deletion_requires_the_original_provider_endpoint() {
    let other_provider = Fixture::new().await;
    for identity in [None, other_provider.options().identity] {
        let f = at_final_stage().await;
        let mut options = f.options();
        options.cleanup_verified = true;
        options.identity = identity;
        let error = f.run("wrong-config", &options).await.unwrap_err();
        assert!(error.to_string().contains("changed since the block stage"));
        f.assert_no_more_http().await;
        other_provider.assert_no_more_http().await;
    }
    let unbound = at_final_stage().await;
    sqlx::query("UPDATE entity_deletion_stage_history SET metadata_json = metadata_json #- '{result,provider_endpoint}' WHERE request_id = $1 AND stage = 'gate_user'")
        .bind(unbound.id).execute(unbound.db.pool()).await.unwrap();
    let mut options = unbound.options();
    options.cleanup_verified = true;
    assert!(unbound
        .run("unbound", &options)
        .await
        .unwrap_err()
        .to_string()
        .contains("inspect the original provider"));
    unbound.assert_no_more_http().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unknown_saved_stage_stops_before_external_deletion() {
    let f = at_final_stage().await;
    let mut options = f.options();
    options.cleanup_verified = true;
    sqlx::query(
        "UPDATE entity_deletion_stage_history SET stage = 'unknown_stage'
         WHERE request_id = $1 AND stage = 'delete_account'",
    )
    .bind(f.id)
    .execute(f.db.pool())
    .await
    .unwrap();
    assert!(f
        .run("restart", &options)
        .await
        .unwrap_err()
        .to_string()
        .contains("unknown workflow stage"));
    assert_ne!(f.inspect().await.request.status, "completed");
    f.assert_no_more_http().await;
}

#[test]
fn cleartext_remote_endpoints_require_a_cluster_service_address() {
    for (host, valid) in [
        ("identity.accounts.svc.cluster.local", true),
        ("identity.example.org", false),
        ("identity.svc.cluster.local", false),
        ("identity.accounts.svc.cluster.local.example.org", false),
    ] {
        let config = IdentityGateConfig::new(&format!("http://{host}"), HTTP_TIMEOUT);
        assert_eq!(config.is_ok(), valid, "{host}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_skip_and_missing_account_survive_restart_without_a_delete_call() {
    for skip in [true, false] {
        let f = Fixture::with_skip_account(skip).await;
        let mut options = f.options();
        options.next_step = true;
        let expected = if skip {
            let separate =
                f.db.user_deletion_store()
                    .submit(&f.pubkey, "submitter", None)
                    .await
                    .unwrap();
            assert_ne!(separate.id, f.id);
            assert_eq!(separate.status, "inventoried");
            assert_eq!(f.run("skip", &options).await.unwrap(), 0);
            super::operator_skip()
        } else {
            let (result, ()) = tokio::join!(f.run("block", &options), async {
                let stream = f
                    .accept_post("/adapter/v1/identity/block-access", &f.subject())
                    .await;
                let mut body = f.subject();
                body["error"] = json!("account_not_found");
                respond_with_status(stream, "404 Not Found", &body).await;
            });
            assert_eq!(result.unwrap(), 0);
            super::account_absent()
        };
        let saved = f.inspect().await;
        assert_eq!(saved.stage_history[0].metadata_json["result"], expected);
        assert_eq!(saved.stage_history[1].stage, "wait_for_draining");
        advance_cleanup_fixture(&f).await;
        if !skip {
            assert_eq!(f.run("verify", &options).await.unwrap(), 3);
            options.cleanup_verified = true;
        }
        assert_eq!(f.run("resume", &options).await.unwrap(), 0);
        let saved = f.inspect().await;
        let final_stage = saved
            .stage_history
            .iter()
            .find(|row| row.stage == "delete_account")
            .unwrap();
        assert_eq!(final_stage.metadata_json["result"], expected);
        assert_eq!(f.run("complete", &options).await.unwrap(), 0);
        let done = f.inspect().await;
        assert_eq!(done.request.status, "completed");
        crate::user::delete_account::assert_saved_warning(&done.stage_history);
        f.assert_no_more_http().await;
    }
}
