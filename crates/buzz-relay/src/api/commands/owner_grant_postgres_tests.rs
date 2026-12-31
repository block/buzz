//! Postgres tests for channel ownership grants under dual control. Each test
//! owns a scratch database: the signer mode is deployment-wide.

use std::sync::Arc;

use axum::http::StatusCode;
use buzz_db::channel_owner_grant::{ChannelSelector, GrantRequest, OwnerGrant, OwnerGrantInput};
use buzz_db::operator_commands::{NewCommand, Step};
use buzz_db::Scope;
use nostr::Keys;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::handlers::operator_rename_postgres_tests::{
    grant_operator, scratch_state, set_signer_mode,
};
use crate::state::AppState;

/// A community with one grantable stream named `name`, two roster
/// operators, and a receiver with a user record.
struct Setup {
    state: Arc<AppState>,
    _scratch: crate::test_support::ScratchDatabase,
    host: String,
    community: buzz_core::CommunityId,
    channel: Uuid,
    a: Keys,
    b: Keys,
    receiver: Keys,
}

async fn setup(prefix: &str, configure: impl FnOnce(&mut crate::config::Config)) -> Setup {
    let (mut state, scratch) = scratch_state(prefix).await;
    let inner = Arc::get_mut(&mut state).expect("unique state");
    let mut config = (*inner.config).clone();
    configure(&mut config);
    inner.config = Arc::new(config);
    let host = format!(
        "{}-{}.example",
        prefix.replace('_', "-"),
        Uuid::new_v4().simple()
    );
    let community = state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .expect("community")
        .id;
    let channel: Uuid = sqlx::query_scalar(
        "INSERT INTO channels (community_id, name, channel_type, created_by) \
         VALUES ($1, 'general', 'stream', $2) RETURNING id",
    )
    .bind(community.as_uuid())
    .bind([9u8; 32].as_slice())
    .fetch_one(state.db.pool())
    .await
    .expect("channel");
    let (a, b, receiver) = (Keys::generate(), Keys::generate(), Keys::generate());
    grant_operator(&state, &a).await;
    grant_operator(&state, &b).await;
    state
        .db
        .ensure_user(Scope::Home(community), &receiver.public_key().to_bytes())
        .await
        .expect("user record");
    Setup {
        state,
        _scratch: scratch,
        host,
        community,
        channel,
        a,
        b,
        receiver,
    }
}

impl Setup {
    fn intent(&self, name: &str) -> Value {
        json!({
            "community_host": self.host,
            "channel_id": self.channel,
            "channel_name": name,
            "pubkey": self.receiver.public_key().to_hex(),
            "reason": "keeps it running",
        })
    }

    /// Propose `intent` as `a` with two signers required.
    async fn propose(&self, intent: &Value) -> Uuid {
        let id = Uuid::new_v4();
        let step = self
            .state
            .db
            .control_plane()
            .propose_operator_command(NewCommand {
                id,
                kind: "channel_owner_grant",
                intent,
                target_community: Some(*self.community.as_uuid()),
                proposed_by: &self.a.public_key().to_bytes(),
            })
            .await
            .expect("propose");
        assert!(matches!(step, Step::Pending(_)), "two signers wait");
        id
    }

    /// Approve `id` as `b` and run the grant; commit only on success.
    async fn approve(&self, id: Uuid) -> Result<Value, (StatusCode, axum::Json<Value>)> {
        let step = self
            .state
            .db
            .control_plane()
            .approve_operator_command(id, &self.b.public_key().to_bytes())
            .await
            .expect("approve");
        let Step::Execute(completion) = step else {
            panic!("the approval completes the quorum");
        };
        let intent = completion.command.intent.clone();
        let (completion, receipt) = super::grant(&self.state, completion, &intent).await?;
        completion.finish(&receipt).await.expect("finish");
        Ok(receipt)
    }

    async fn role(&self) -> Option<String> {
        sqlx::query_scalar(
            "SELECT role::text FROM channel_members \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 AND removed_at IS NULL",
        )
        .bind(self.community.as_uuid())
        .bind(self.channel)
        .bind(self.receiver.public_key().to_bytes().as_slice())
        .fetch_optional(self.state.db.pool())
        .await
        .expect("role")
    }

    async fn refused(&self, intent: &Value) -> String {
        let id = self.propose(intent).await;
        let (status, body) = self.approve(id).await.expect_err("refused");
        assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
        let command = self
            .state
            .db
            .control_plane()
            .get_operator_command(id)
            .await
            .expect("read")
            .expect("command");
        assert!(command.receipt.is_none(), "a refusal leaves it pending");
        assert_eq!(self.role().await, None, "nothing was granted");
        body["code"].as_str().expect("code").to_owned()
    }
}

/// A direct grant made with one signer still replays its receipt after the
/// switch to two; a new direct grant is refused under the mode lock.
/// Mutation: drop `require_single_signer` from the store grant → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_direct_grant_is_refused_with_two_signers_but_still_replays() {
    let s = setup("grant_direct", |_| {}).await;
    let actor = s.a.public_key().to_bytes();
    let receiver = s.receiver.public_key().to_bytes();
    let request = |request_id| GrantRequest {
        community_id: s.community,
        request_id,
        actor_pubkey: &actor,
        receiver: &receiver,
        reason: None,
        channel: ChannelSelector::Id(s.channel),
    };
    let (state, community, channel) = (&s.state, s.community, s.channel);
    let direct = |request| async move {
        state
            .db
            .grant_channel_owner(
                Scope::Channel(community, channel),
                &OwnerGrantInput {
                    request,
                    channel_id: channel,
                },
            )
            .await
    };
    let first = Uuid::new_v4();
    let OwnerGrant::Granted(receipt) = direct(request(first)).await.expect("grant") else {
        panic!("one signer grants directly");
    };

    set_signer_mode(&s.state, 2).await;
    let stored = s
        .state
        .db
        .find_channel_owner_grant(Scope::Community(s.community), &request(first))
        .await
        .expect("lookup");
    assert_eq!(stored, Some(OwnerGrant::Replayed(receipt)));
    assert!(matches!(
        direct(request(Uuid::new_v4())).await,
        Err(buzz_db::DbError::DualControlRequired)
    ));
}

/// An approved command grants once, records the proposer as the actor, and
/// a retried approval returns the same receipt without granting again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_approved_command_grants_once() {
    let s = setup("grant_command", |_| {}).await;
    set_signer_mode(&s.state, 2).await;
    let id = s.propose(&s.intent("general")).await;
    let receipt = s.approve(id).await.expect("grant");
    assert_eq!(receipt["channel_name"], "general");
    assert_eq!(s.role().await.as_deref(), Some("owner"));
    let actors: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT actor_pubkey FROM moderation_actions \
         WHERE community_id = $1 AND action = 'channel_owner_grant' \
         UNION ALL SELECT actor_pubkey FROM relay_admin_actions \
         WHERE report_community_id = $1 AND request_id = $2",
    )
    .bind(s.community.as_uuid())
    .bind(id)
    .fetch_all(s.state.db.pool())
    .await
    .expect("actors");
    assert_eq!(actors, vec![s.a.public_key().to_bytes().to_vec(); 2]);

    let Step::Done(command) = s
        .state
        .db
        .control_plane()
        .approve_operator_command(id, &s.b.public_key().to_bytes())
        .await
        .expect("retry")
    else {
        panic!("a retry replays the executed command");
    };
    assert_eq!(command.receipt, Some(receipt));
    let grants: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM relay_admin_actions WHERE report_community_id = $1",
    )
    .bind(s.community.as_uuid())
    .fetch_one(s.state.db.pool())
    .await
    .expect("count");
    assert_eq!(grants, 1);
}

/// A stale channel name, or a receiver who became staff or a service
/// operator after the proposal, is refused at approval and grants nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_approval_refuses_a_stale_name_or_an_ineligible_receiver() {
    let s = setup("grant_refused", |_| {}).await;
    set_signer_mode(&s.state, 2).await;
    assert_eq!(
        s.refused(&s.intent("renamed")).await,
        "channel_name_mismatch"
    );

    let receiver = s.receiver.public_key().to_bytes();
    sqlx::query("INSERT INTO service_operators (pubkey, command_id) VALUES ($1, $2)")
        .bind(receiver.as_slice())
        .bind(Uuid::new_v4())
        .execute(s.state.db.pool())
        .await
        .expect("service operator");
    assert_eq!(s.refused(&s.intent("general")).await, "target_is_staff");
    sqlx::query("DELETE FROM service_operators")
        .execute(s.state.db.pool())
        .await
        .expect("revoke");

    let intent = s.intent("general");
    let id = s.propose(&intent).await;
    // Appointed directly while the relay briefly needs one signer.
    set_signer_mode(&s.state, 1).await;
    grant_operator(&s.state, &s.receiver).await;
    set_signer_mode(&s.state, 2).await;
    let (_, body) = s.approve(id).await.expect_err("now staff");
    assert_eq!(body["code"], "target_is_staff");
    assert_eq!(s.role().await, None);
}

/// An operator from the relay's configuration is not in the roster tables,
/// and is still refused as a receiver.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_approval_refuses_a_configured_operator() {
    let configured = Keys::generate();
    let hex = configured.public_key().to_hex();
    let mut s = setup("grant_configured", |config| {
        config.relay_operator_pubkeys.push(hex.clone())
    })
    .await;
    s.receiver = configured;
    s.state
        .db
        .ensure_user(
            Scope::Home(s.community),
            &s.receiver.public_key().to_bytes(),
        )
        .await
        .expect("user record");
    set_signer_mode(&s.state, 2).await;
    assert_eq!(s.refused(&s.intent("general")).await, "target_is_staff");
}

/// Through the command API: a malformed intent is refused at proposal, and
/// a grant to either signer is refused at approval, leaving the command
/// pending with nothing written.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_command_api_refuses_a_signer_as_receiver() {
    let s = setup("grant_signer", |_| {}).await;
    set_signer_mode(&s.state, 2).await;
    let api = |keys: &Keys, step: &'static str, id: Uuid, body: Value| {
        let (state, signer) = (s.state.clone(), keys.public_key());
        async move {
            let body = serde_json::to_vec(&body).expect("body");
            match step {
                "propose" => super::super::propose(&state, &signer, id, &body).await,
                _ => super::super::approve(&state, &signer, id, &body).await,
            }
        }
    };

    let mut malformed = s.intent("general");
    malformed
        .as_object_mut()
        .expect("object")
        .remove("channel_name");
    let (status, body) = api(
        &s.a,
        "propose",
        Uuid::new_v4(),
        json!({ "kind": "channel_owner_grant", "intent": malformed }),
    )
    .await
    .expect_err("malformed");
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_intent"))
    );

    for signer in [&s.a, &s.b] {
        let mut intent = s.intent("general");
        intent["pubkey"] = json!(signer.public_key().to_hex());
        let id = Uuid::new_v4();
        let proposed = api(
            &s.a,
            "propose",
            id,
            json!({ "kind": "channel_owner_grant", "intent": intent }),
        )
        .await
        .expect("propose");
        assert_eq!(proposed["status"], "pending", "{:?}", proposed.0);
        let (status, body) = api(&s.b, "approve", id, json!({}))
            .await
            .expect_err("a signer never receives");
        assert_eq!(
            (status, &body["code"]),
            (StatusCode::CONFLICT, &json!("target_is_staff"))
        );
        let command = s
            .state
            .db
            .control_plane()
            .get_operator_command(id)
            .await
            .expect("read")
            .expect("command");
        assert!(command.approved_by.is_none() && command.receipt.is_none());
    }
    let written: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_members WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(s.community.as_uuid())
    .bind(s.channel)
    .fetch_one(s.state.db.pool())
    .await
    .expect("count");
    assert_eq!(written, 0, "nothing was granted");
}
