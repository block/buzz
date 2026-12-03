//! Postgres-backed tests for NIP-SL: accepting schedule instructions through
//! ingest.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use buzz_auth::Scope;
use buzz_core::kind::KIND_SCHEDULE_INSTRUCTION;
use buzz_db::scheduled_send::{ActiveSchedule, InstructionOutcome, ScheduleInstruction};
use buzz_feature_flags::{BooleanFlag, EvaluationContext, FlagEvaluator, IntegerFlag};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::json;
use uuid::Uuid;

use super::group_state_postgres_tests::create_channel;
use super::scheduled_send::{
    ACCEPTING_FLAG, DUPLICATE, MAX_CONTENT_LEN, MAX_NOT_BEFORE_DELTA, MAX_PENDING,
};
use super::system_channel_postgres_tests::{fixture, req, Fixture, LiveReq};
use crate::handlers::ingest::{ingest_event, HttpAuthMethod, IngestAuth, IngestError};
use crate::state::AppState;

/// Boolean flags a test turns on and off by key.
#[derive(Default)]
pub(super) struct Switches(Mutex<HashSet<&'static str>>);

impl Switches {
    pub(super) fn set(&self, flag: BooleanFlag, on: bool) {
        let mut keys = self.0.lock().expect("switches");
        if on {
            keys.insert(flag.key());
        } else {
            keys.remove(flag.key());
        }
    }
}

impl FlagEvaluator for Switches {
    fn evaluate_bool(&self, flag: BooleanFlag, _: &EvaluationContext) -> bool {
        self.0.lock().expect("switches").contains(flag.key())
    }

    fn evaluate_int(&self, flag: IntegerFlag, _: &EvaluationContext) -> i64 {
        flag.default()
    }
}

/// A relay that accepts schedules, an author and a channel the author owns.
pub(super) struct Bench {
    pub(super) f: Fixture,
    pub(super) switches: Arc<Switches>,
    pub(super) author: Keys,
    pub(super) channel: Uuid,
    pub(super) now: i64,
}

/// Make `state` read its flags from `switches`.
pub(super) fn switch(state: &mut Arc<AppState>, switches: &Arc<Switches>) {
    Arc::get_mut(state)
        .expect("the test owns its state")
        .feature_flags = Arc::new(crate::feature_flags::FeatureFlags::from_evaluator(
        "test",
        switches.clone(),
    ));
}

pub(super) async fn bench() -> Bench {
    bench_with(|_, _| {}).await
}

pub(super) async fn bench_with(
    configure: impl FnOnce(&mut AppState, &buzz_core::TenantContext),
) -> Bench {
    let mut f = fixture().await;
    let switches = Arc::new(Switches::default());
    switches.set(ACCEPTING_FLAG, true);
    switch(&mut f.state, &switches);
    {
        let state = Arc::get_mut(&mut f.state).expect("fresh fixture state is unique");
        let mut config = (*state.config).clone();
        config.relay_private_key = Some(state.relay_keypair.secret_key().to_secret_hex());
        state.config = Arc::new(config);
    }
    configure(
        Arc::get_mut(&mut f.state).expect("fresh fixture state is unique"),
        &f.tenant,
    );
    let author = Keys::generate();
    let channel = create_channel(&f.state, &f.tenant, &author, &[]).await;
    Bench {
        f,
        switches,
        author,
        channel,
        now: chrono::Utc::now().timestamp(),
    }
}

pub(super) fn signed(
    keys: &Keys,
    kind: u32,
    created_at: i64,
    tags: &[&[&str]],
    content: &str,
) -> Event {
    EventBuilder::new(Kind::Custom(kind as u16), content)
        .tags(
            tags.iter()
                .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
        )
        .custom_created_at(Timestamp::from(created_at as u64))
        .sign_with_keys(keys)
        .expect("signed event")
}

pub(super) fn new_address() -> String {
    Uuid::new_v4().simple().to_string()
}

impl Bench {
    /// A kind 9 by the author for the bench channel, dated `at`.
    fn message(&self, at: i64) -> Event {
        signed(
            &self.author,
            9,
            at,
            &[&["h", &self.channel.to_string()]],
            "hello",
        )
    }

    /// An active instruction by the author carrying `plaintext`, created at
    /// `created_at`.
    pub(super) fn sealed(
        &self,
        address: &str,
        generation: u32,
        not_before: i64,
        created_at: i64,
        plaintext: &str,
    ) -> Event {
        signed(
            &self.author,
            KIND_SCHEDULE_INSTRUCTION,
            created_at,
            &[
                &["d", address],
                &["not_before", &not_before.to_string()],
                &["generation", &generation.to_string()],
            ],
            plaintext,
        )
    }

    /// An active instruction for a well-formed message due at `not_before`.
    fn active(&self, address: &str, generation: u32, not_before: i64, created_at: i64) -> Event {
        let message = serde_json::to_string(&self.message(not_before)).expect("message json");
        self.sealed(address, generation, not_before, created_at, &message)
    }

    pub(super) fn cancel(&self, address: &str, generation: u32, created_at: i64) -> Event {
        signed(
            &self.author,
            KIND_SCHEDULE_INSTRUCTION,
            created_at,
            &[&["d", address], &["generation", &generation.to_string()]],
            "",
        )
    }

    /// Submit `event` as the author. `Ok` is the message of an accepted
    /// event, `Err` the message of a refusal.
    pub(super) async fn submit(&self, event: &Event) -> Result<String, String> {
        let auth = IngestAuth::Http {
            pubkey: self.author.public_key(),
            scopes: Scope::all_non_admin(),
            auth_method: HttpAuthMethod::Nip98,
        };
        match ingest_event(&self.f.state, &self.f.tenant, event.clone(), auth).await {
            Ok(result) => {
                assert!(result.accepted, "not accepted: {}", result.message);
                Ok(result.message)
            }
            Err(IngestError::Rejected(message) | IngestError::AuthFailed(message)) => Err(message),
            Err(error) => panic!("unexpected ingest error: {error:?}"),
        }
    }

    /// The ids of the instructions the author can read.
    pub(super) async fn instructions(&self) -> Vec<String> {
        let filter = json!({
            "kinds": [KIND_SCHEDULE_INSTRUCTION],
            "authors": [self.author.public_key().to_hex()],
        });
        let mut ids = req(&self.f, &self.author, filter).await;
        ids.sort();
        ids
    }

    /// The ids of the messages stored in the bench channel.
    async fn messages(&self) -> Vec<String> {
        let filter = json!({"kinds": [9], "#h": [self.channel.to_string()]});
        req(&self.f, &self.author, filter).await
    }
}

fn refused(message: &str) -> Result<String, String> {
    Err(message.to_string())
}

/// One address through its life: scheduled, resent, edited, cancelled and
/// closed, with each refusal the stored head decides.
/// Mutation: drop the check-only return from ingest → RED (the message is
/// stored when it is scheduled). Drop the head check ahead of the timestamp
/// window → RED (an old resend is refused). Skip the Accepting switch for
/// active instructions, or apply it to cancels → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_address_is_scheduled_replaced_and_cancelled() {
    let b = bench().await;
    let (address, due) = (new_address(), b.now + 3600);
    let own = json!({
        "kinds": [KIND_SCHEDULE_INSTRUCTION],
        "authors": [b.author.public_key().to_hex()],
    });
    let mut live = LiveReq::open(&b.f, &b.author, json!([own])).await;

    // Head rules on an empty address: cancel requires an existing send and
    // opening requires generation 1.
    assert_eq!(
        b.submit(&b.cancel(&address, 2, b.now - 3)).await,
        refused("invalid: no such send")
    );
    assert_eq!(
        b.submit(&b.active(&address, 2, due, b.now - 3)).await,
        refused("invalid: stale generation")
    );

    // Schedule: stored, delivered to the author, and the message is not sent.
    let first = b.active(&address, 1, due, b.now - 2);
    assert_eq!(b.submit(&first).await, Ok(String::new()));
    assert_eq!(live.next_event().await.2, first.id.to_hex());
    assert_eq!(b.instructions().await, [first.id.to_hex()]);
    assert!(b.messages().await.is_empty());
    assert_eq!(b.submit(&first).await, Ok(DUPLICATE.to_string()));

    // Edit: generation 2 dated before generation 1 loses NIP-01 ordering; a
    // newer generation 2 replaces the stored instruction.
    assert_eq!(
        b.submit(&b.active(&address, 2, due + 60, b.now - 3)).await,
        refused("invalid: stale replacement")
    );
    let second = b.active(&address, 2, due + 60, b.now - 1);
    assert_eq!(b.submit(&second).await, Ok(String::new()));
    assert_eq!(live.next_event().await.2, second.id.to_hex());
    assert_eq!(b.instructions().await, [second.id.to_hex()]);
    assert_eq!(
        b.submit(&b.active(&address, 2, due, b.now)).await,
        refused("invalid: stale generation")
    );

    // With accepting off, an edit is refused and the cancel is not.
    b.switches.set(ACCEPTING_FLAG, false);
    assert_eq!(
        b.submit(&b.active(&address, 3, due, b.now)).await,
        refused("restricted: send later disabled")
    );
    let cancel = b.cancel(&address, 3, b.now);
    assert_eq!(b.submit(&cancel).await, Ok(String::new()));
    assert_eq!(live.next_event().await.2, cancel.id.to_hex());
    assert_eq!(b.instructions().await, [cancel.id.to_hex()]);
    b.switches.set(ACCEPTING_FLAG, true);

    // The address is closed.
    assert_eq!(b.submit(&cancel).await, Ok(DUPLICATE.to_string()));
    assert_eq!(
        b.submit(&b.active(&address, 4, due, b.now)).await,
        refused("invalid: send ended")
    );

    // An instruction older than the timestamp window is refused, unless it
    // already is the head of its address.
    let (old_address, long_ago) = (new_address(), b.now - 2000);
    let old = b.active(&old_address, 1, due, long_ago);
    assert_eq!(
        b.submit(&old).await,
        refused("invalid: event timestamp too far from server time")
    );
    let stored =
        b.f.state
            .db
            .store_schedule_instruction(
                b.f.tenant.community(),
                &ScheduleInstruction {
                    event: &old,
                    schedule_id: &old_address,
                    generation: 1,
                    active: Some(ActiveSchedule {
                        not_before: due,
                        channel_id: b.channel,
                        owner: None,
                    }),
                    nip_fi: None,
                    disconnect_modes: &[buzz_db::NipFiDisconnectMode::Enforce],
                    max_pending: MAX_PENDING,
                },
                b.now,
            )
            .await
            .expect("store the old instruction");
    assert_eq!(stored, InstructionOutcome::Stored);
    assert_eq!(b.submit(&old).await, Ok(DUPLICATE.to_string()));

    assert!(b.messages().await.is_empty());
    live.assert_quiet("author").await;
}

/// Relay-state acceptance checks (time window, channel membership, archived
/// channel, timeout) refuse active instructions without storing anything; a
/// send within clock tolerance succeeds and a timeout still allows cancel.
/// Pure envelope/JSON grammar cases are covered by `scheduled_send::tests`.
/// Mutation: drop the check-only pass of the message through ingest → RED
/// (the archived-channel, non-member and timeout rows are accepted).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_active_instruction_meets_every_check_before_it_is_stored() {
    let b = bench().await;
    let due = b.now + 3600;
    let stranger = Keys::generate();
    let scheduled_for = |channel: Uuid| {
        let msg = signed(&b.author, 9, due, &[&["h", &channel.to_string()]], "hello");
        b.sealed(
            &new_address(),
            1,
            due,
            b.now,
            &serde_json::to_string(&msg).expect("event json"),
        )
    };

    let private = create_channel(
        &b.f.state,
        &b.f.tenant,
        &stranger,
        &[&["visibility", "private"]],
    )
    .await;
    let archived = create_channel(&b.f.state, &b.f.tenant, &b.author, &[]).await;
    b.f.state
        .db
        .archive_channel(b.f.tenant.community(), archived)
        .await
        .expect("archive");

    let far = b.now + MAX_NOT_BEFORE_DELTA + 60;
    let cases = [
        (
            "invalid: not_before in the past",
            b.active(&new_address(), 1, b.now - 120, b.now),
        ),
        (
            "invalid: not_before too far",
            b.active(&new_address(), 1, far, b.now),
        ),
        (
            "restricted: message: not a channel member",
            scheduled_for(private),
        ),
        (
            "restricted: message: channel is archived",
            scheduled_for(archived),
        ),
    ];
    for (refusal, event) in &cases {
        assert_eq!(b.submit(event).await, refused(refusal));
    }
    assert!(b.instructions().await.is_empty());

    // A send now, inside the clock tolerance, is accepted.
    let kept = new_address();
    let send_now = b.active(&kept, 1, b.now - 30, b.now);
    assert_eq!(b.submit(&send_now).await, Ok(String::new()));

    // A timed-out author cannot schedule and can still cancel.
    let muted_until = chrono::Utc::now() + chrono::Duration::hours(1);
    b.f.state
        .db
        .timeout_community_member(
            b.f.tenant.community(),
            &b.author.public_key().to_bytes(),
            &stranger.public_key().to_bytes(),
            muted_until,
            None,
        )
        .await
        .expect("time out the author");
    b.f.state.invalidate_restrictions(&b.f.tenant);
    assert_eq!(
        b.submit(&b.active(&new_address(), 1, due, b.now)).await,
        refused(&format!(
            "restricted: message: you are timed out until {}",
            muted_until.timestamp()
        ))
    );
    let cancel = b.cancel(&kept, 2, b.now + 1);
    assert_eq!(b.submit(&cancel).await, Ok(String::new()));
    assert_eq!(b.instructions().await, [cancel.id.to_hex()]);
    assert!(b.messages().await.is_empty());
}

/// Instructions whose JSON content exceeds the generic 256 KiB event cap (but
/// fits within NIP-SL's advertised 384 KiB `max_content_len`) are accepted,
/// instructions above 384 KiB are rejected, and a NIP-FI deferred admission
/// missing a storage-sampled `admission_time` fails closed instead of falling
/// back to pod-local `Utc::now()`.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn scheduled_send_content_cap_and_missing_storage_admission_time_fail_closed() {
    let b = bench().await;
    let due = b.now + 3600;
    let h = b.channel.to_string();

    // A full 256 KiB live message serializes past 256 KiB with its JSON fields
    // and tags, yet fits well within the advertised 384 KiB instruction limit.
    let inner_body = "a".repeat(256 * 1024);
    let inner_event = signed(&b.author, 9, due, &[&["h", &h]], &inner_body);
    let inner_json = serde_json::to_string(&inner_event).expect("json");
    assert!(inner_json.len() > 256 * 1024 && inner_json.len() <= MAX_CONTENT_LEN);
    let big_addr = new_address();
    let big_instr = b.sealed(&big_addr, 1, due, b.now, &inner_json);
    assert_eq!(b.submit(&big_instr).await, Ok(String::new()));

    // Above 384 KiB MUST be rejected at NIP-SL check 4 (`invalid: malformed
    // instruction`), after check 3 (stale `created_at` fires first even when
    // content exceeds `MAX_CONTENT_LEN`).
    let over_cap = "x".repeat(MAX_CONTENT_LEN + 1);
    let over_instr = b.sealed(&new_address(), 1, due, b.now, &over_cap);
    assert_eq!(
        b.submit(&over_instr).await,
        Err("invalid: malformed instruction".to_string())
    );
    let stale_over_instr = b.sealed(&new_address(), 1, due, b.now - 3600, &over_cap);
    assert_eq!(
        b.submit(&stale_over_instr).await,
        Err("invalid: event timestamp too far from server time".to_string())
    );

    // An inner message exceeding the live 256 KiB content cap fails NIP-SL
    // check 10 with `invalid: message: ...`, not `restricted: message: ...`.
    let too_big_inner_body = "b".repeat(256 * 1024 + 1);
    let too_big_inner = signed(&b.author, 9, due, &[&["h", &h]], &too_big_inner_body);
    let too_big_inner_json = serde_json::to_string(&too_big_inner).expect("json");
    assert!(too_big_inner_json.len() <= MAX_CONTENT_LEN);
    let too_big_instr = b.sealed(&new_address(), 1, due, b.now, &too_big_inner_json);
    let err = b
        .submit(&too_big_instr)
        .await
        .expect_err("inner >256 KiB must fail check 10");
    assert!(
        err.starts_with("invalid: message: "),
        "check 10 validity failure must keep invalid: message: prefix, got {err}"
    );

    // Without a configured NIP-11 `self` key (`relay_private_key = None`),
    // `accept()` refuses active instructions with `restricted: send later disabled`
    // while still permitting empty-content cancels (NIP-SL check 8).
    let b_no_key = bench_with(|state, _| {
        let mut config = (*state.config).clone();
        config.relay_private_key = None;
        state.config = Arc::new(config);
    })
    .await;
    assert_eq!(
        b_no_key
            .submit(&b_no_key.active(&new_address(), 1, b_no_key.now + 3600, b_no_key.now))
            .await,
        Err("restricted: send later disabled".to_string())
    );
    assert_eq!(
        b_no_key
            .submit(&b_no_key.cancel(&new_address(), 2, b_no_key.now))
            .await,
        Err("invalid: no such send".to_string()),
        "cancels must bypass check 8 even when relay_can_run_send_later is false"
    );

    // Warm `membership_cache` on a soft-deleted channel must return a permanent
    // check-11 refusal (`restricted: message: channel not found`), never a
    // transient `error:` / HTTP 500.
    let deleted_ch = create_channel(&b.f.state, &b.f.tenant, &b.author, &[]).await;
    assert!(b
        .f
        .state
        .is_member_cached(
            b.f.tenant.community(),
            deleted_ch,
            &b.author.public_key().to_bytes()
        )
        .await
        .expect("warm membership cache"));
    sqlx::query("UPDATE channels SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(b.f.tenant.community().as_uuid())
        .bind(deleted_ch)
        .execute(b.f.state.db.pool())
        .await
        .expect("soft-delete channel without invalidating cache");
    let deleted_inner = signed(
        &b.author,
        9,
        b.now + 3600,
        &[&["h", &deleted_ch.to_string()]],
        "to deleted channel",
    );
    let deleted_instr = b.sealed(
        &new_address(),
        1,
        b.now + 3600,
        b.now,
        &serde_json::to_string(&deleted_inner).expect("message json"),
    );
    assert_eq!(
        b.submit(&deleted_instr).await,
        Err("restricted: message: channel not found".to_string()),
        "warm membership_cache on a soft-deleted channel must refuse permanently, not return error:"
    );

    // Fail-closed when a NIP-FI deferred admission has `admission_time: None`.
    let assertion = buzz_auth::VerifiedAssertion::new_for_test(b.author.public_key());
    let deferred = crate::handlers::ingest::DeferredActionAdmission {
        nip_fi: Some(crate::handlers::ingest::DeferredNipFi::from_assertion(
            &assertion, None, None,
        )),
        nip_oa_auth_tag: None,
        admitted_owner: None,
    };
    let auth = IngestAuth::Http {
        pubkey: b.author.public_key(),
        scopes: buzz_auth::Scope::all_known(),
        auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
    };
    let res = crate::handlers::ingest::ingest_event_with_deferred_admission(
        &b.f.state,
        &b.f.tenant,
        b.active(&new_address(), 1, due, b.now),
        auth,
        Some(deferred),
    )
    .await;
    assert!(
        matches!(res, Err(IngestError::Internal(_))),
        "NIP-FI admission without storage clock sample must fail closed"
    );
}

/// Real WebSocket and HTTP router regression test covering:
/// 1. `router::nip11_or_ws_handler` -> `connection::handle_connection` ->
///    `handlers::event` propagates Postgres `admission_time` (`T0`) into
///    `SessionAdmissionGate`, accepts a `kind:30360` before disconnect, and
///    rejects a subsequent `kind:30360` on the same surviving socket with
///    `restricted: authorization denied` once a past-`until` disconnect
///    (`T0 <= recorded_at`, `until < now`) is recorded.
/// 2. An unused/expired NIP-OA `auth` tag on a WS NIP-42 AUTH whose owner is
///    supplied by a NIP-FI agent token, or an unverified `x-auth-tag` header on
///    HTTP `POST /events`, is not forwarded as a deferred NIP-OA credential and
///    does not cause a false refusal.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn ws_live_connection_propagates_admission_time_fences_past_until_disconnect_and_ignores_unused_nip_oa_tag(
) {
    use crate::api::nip_fi::route_integration_tests::{
        jwks_config, test_jwks, TEST_KID, TEST_PRIVATE_KEY_PEM,
    };
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use futures_util::{SinkExt, StreamExt};
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    use tower::ServiceExt;

    let issuer = format!("https://idp-ws-{}.example.test", Uuid::new_v4().simple());
    let key_source = Arc::new(
        buzz_auth::ProductionJwksSource::new(
            vec![jwks_config(&issuer)],
            buzz_auth::HttpJwksFetcher::new(),
        )
        .expect("key source"),
    );
    key_source
        .seed_snapshot_for_test(&issuer, test_jwks())
        .await;

    // Configure NIP-FI Enforce + deferred actions before channel creation so
    // `AppState` is uniquely owned.
    let issuer_for_cfg = issuer.clone();
    let key_source_for_cfg = Arc::clone(&key_source);
    let b = bench_with(move |state, tenant| {
        let community_uri = format!("https://{}", tenant.host());
        let mut cfg = (*state.config).clone();
        cfg.require_relay_membership = false;
        cfg.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
        cfg.nip_fi.max_connection_lifetime_secs = 3600;
        let contract = buzz_auth::JwksSourceContract::new(
            format!("{issuer_for_cfg}/.well-known/jwks.json"),
            300,
            86400,
        )
        .expect("jwks contract");
        let policy = buzz_auth::IssuerPolicy::new(
            issuer_for_cfg.clone(),
            vec![community_uri.clone()],
            buzz_auth::TokenClass::DedicatedNipFi,
            buzz_auth::FreshnessClass::OfflineJwt,
            vec![Algorithm::ES256],
            30,
            3600,
            None,
            contract,
        )
        .expect("issuer policy");
        cfg.nip_fi.registry.insert(policy);
        cfg.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test_many(
            &[&community_uri],
            &[&issuer_for_cfg],
        );
        let verifier = Arc::new(buzz_auth::FederatedAssertionVerifier::new(
            cfg.nip_fi.registry.clone(),
            key_source_for_cfg,
        ));
        state.config = Arc::new(cfg);
        state.nip_fi_verifier = Some(verifier);
    })
    .await;
    let host = b.f.tenant.host().to_owned();
    let community_uri = format!("https://{host}");

    let mint_login = |subject: &Keys, owner: Option<&Keys>| -> String {
        let now = chrono::Utc::now().timestamp();
        let mut claims = json!({
            "iss": issuer,
            "aud": community_uri,
            "sub": format!("user-{}", subject.public_key().to_hex()),
            "iat": now,
            "exp": now + 600,
            "nostr_pubkey": subject.public_key().to_hex(),
        });
        let mut header = Header::new(Algorithm::ES256);
        if let Some(owner) = owner {
            claims["nostr_owner_pubkey"] = json!(owner.public_key().to_hex());
            header.typ = Some("nip-fi-agent+jwt".to_owned());
        } else {
            header.typ = Some("nip-fi+jwt".to_owned());
        }
        header.kid = Some(TEST_KID.to_owned());
        let signing = EncodingKey::from_ec_pem(TEST_PRIVATE_KEY_PEM.as_bytes()).expect("ec key");
        encode(&header, &claims, &signing).expect("encode jwt")
    };

    // Warm the per-process storage clock anchor so live WS + HTTP admissions
    // exercise `StorageClockAnchor` -> `admitted_at_storage` -> `accept()` end-to-end.
    b.f.state.refresh_storage_clock_anchor().await;

    // Start a real TCP server running the production axum router (`nip11_or_ws_handler` -> `handle_connection`).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let router = crate::router::build_router(Arc::clone(&b.f.state));
    let server_router = router.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            server_router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    let relay_ws_url = format!(
        "{}://{host}",
        if b.f.state.config.relay_url.starts_with("wss://") {
            "wss"
        } else {
            "ws"
        }
    );

    async fn next_ws_json(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> serde_json::Value {
        loop {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                .await
                .expect("ws frame timeout");
            match frame {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).unwrap(),
                other => panic!("expected text ws frame, got {other:?}"),
            }
        }
    }

    let connect_and_auth = |keys: &Keys, token: &str, extra_auth_tag: Option<Tag>| {
        let host = host.clone();
        let relay_ws_url = relay_ws_url.clone();
        let token = token.to_owned();
        let keys = keys.clone();
        async move {
            let mut req = format!("ws://{addr}/")
                .into_client_request()
                .expect("ws request");
            req.headers_mut().insert("host", host.parse().unwrap());
            req.headers_mut().insert(
                "nostr-federated-identity",
                format!("Bearer {token}").parse().unwrap(),
            );
            let (mut socket, _) = tokio_tungstenite::connect_async(req)
                .await
                .expect("ws upgrade");
            let challenge = loop {
                let parsed = next_ws_json(&mut socket).await;
                if parsed[0] == "AUTH" {
                    break parsed[1].as_str().unwrap().to_owned();
                }
            };
            let mut tags = vec![
                Tag::parse(["relay", &relay_ws_url]).unwrap(),
                Tag::parse(["challenge", &challenge]).unwrap(),
            ];
            tags.extend(extra_auth_tag);
            let auth_event = EventBuilder::new(Kind::Authentication, "")
                .tags(tags)
                .sign_with_keys(&keys)
                .expect("sign nip42");
            let auth_id = auth_event.id.to_hex();
            socket
                .send(Message::Text(
                    json!(["AUTH", auth_event]).to_string().into(),
                ))
                .await
                .expect("send AUTH");
            loop {
                let parsed = next_ws_json(&mut socket).await;
                if parsed[0] == "OK" && parsed[1] == auth_id {
                    assert_eq!(parsed[2], true, "NIP-42 AUTH must succeed: {parsed}");
                    break;
                }
            }
            socket
        }
    };

    async fn send_event_and_read_ok(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        event: &Event,
    ) -> (bool, String) {
        let event_id = event.id.to_hex();
        socket
            .send(Message::Text(json!(["EVENT", event]).to_string().into()))
            .await
            .expect("send EVENT");
        loop {
            let parsed = next_ws_json(socket).await;
            if parsed[0] == "OK" && parsed[1] == event_id {
                return (
                    parsed[2].as_bool().expect("ok bool"),
                    parsed[3].as_str().unwrap_or_default().to_owned(),
                );
            }
        }
    }

    // 1. Live WS session through `nip11_or_ws_handler` -> `handle_connection`:
    //    accepts a `kind:30360` before disconnect (proving `admission_time` is `Some(T0)`),
    //    then gets `restricted: authorization denied` after a past-`until` disconnect.
    let due = chrono::Utc::now().timestamp() + 3600;
    let now = chrono::Utc::now().timestamp();
    let token = mint_login(&b.author, None);
    let mut socket = connect_and_auth(&b.author, &token, None).await;

    let first_ev = b.active(&new_address(), 1, due, now);
    let (ok1, msg1) = send_event_and_read_ok(&mut socket, &first_ev).await;
    assert!(
        ok1,
        "live WS session with propagated T0 must accept: {msg1}"
    );

    let (db_now_secs, _) = b.f.state.db.storage_clock_now().await.expect("db clock");
    let claim = buzz_db::NipFiCommandClaim {
        issuer: &issuer,
        jti: "ws-live-past-until",
        ttl_secs: 300,
        target_pubkey: b.author.public_key().to_bytes(),
        revoke_through: None,
        until_secs: db_now_secs - 10, // `until` already in the past; `recorded_at >= T0`
        until_nanos: 0,
        active_capacity: 100,
        retained_capacity: 100,
        max_connection_lifetime_secs: 3600,
    };
    assert_eq!(
        b.f.state
            .db
            .claim_nip_fi_disconnect(buzz_db::NipFiDisconnectMode::Enforce, &claim)
            .await
            .expect("record past-until disconnect"),
        buzz_db::NipFiClaimOutcome::Claimed
    );

    let second_ev = b.active(&new_address(), 1, due, now);
    let (ok2, msg2) = send_event_and_read_ok(&mut socket, &second_ev).await;
    assert!(!ok2, "fenced surviving WS session must be rejected");
    assert_eq!(msg2, "restricted: authorization denied");
    let _ = socket.close(None).await;

    // 2. Live WS NIP-FI agent token supersedes an expired/narrow NIP-OA `auth` tag on AUTH:
    //    the unused NIP-OA tag MUST NOT be stored on the gate or refuse a later-`due` schedule.
    let owner = Keys::generate();
    let agent = Keys::generate();
    let agent_channel = create_channel(&b.f.state, &b.f.tenant, &agent, &[]).await;
    let narrow_tag_json = buzz_sdk::nip_oa::compute_auth_tag(
        &owner,
        &agent.public_key(),
        &format!("created_at<{}", now + 60),
    )
    .expect("compute narrow auth tag");
    let narrow_tag = buzz_sdk::nip_oa::parse_auth_tag(&narrow_tag_json).expect("parse tag");
    let agent_token = mint_login(&agent, Some(&owner));
    let mut agent_socket = connect_and_auth(&agent, &agent_token, Some(narrow_tag)).await;

    let agent_msg = signed(
        &agent,
        9,
        due,
        &[&["h", &agent_channel.to_string()]],
        "scheduled via token owner",
    );
    let agent_instr = signed(
        &agent,
        KIND_SCHEDULE_INSTRUCTION,
        now,
        &[
            &["d", &new_address()],
            &["not_before", &due.to_string()],
            &["generation", "1"],
        ],
        &serde_json::to_string(&agent_msg).expect("json"),
    );
    let (agent_ok, agent_msg_text) = send_event_and_read_ok(&mut agent_socket, &agent_instr).await;
    assert!(
        agent_ok,
        "NIP-FI token owner must supersede narrow/unused NIP-OA tag on WS AUTH: {agent_msg_text}"
    );
    let _ = agent_socket.close(None).await;

    // 3. HTTP `POST /events` ignores an unverified/malformed `x-auth-tag` header
    //    when no NIP-OA owner was verified (direct member / open relay).
    let http_author = Keys::generate();
    let http_channel = create_channel(&b.f.state, &b.f.tenant, &http_author, &[]).await;
    let http_msg = signed(
        &http_author,
        9,
        due,
        &[&["h", &http_channel.to_string()]],
        "scheduled over http with bogus x-auth-tag",
    );
    let http_instr = signed(
        &http_author,
        KIND_SCHEDULE_INSTRUCTION,
        now,
        &[
            &["d", &new_address()],
            &["not_before", &due.to_string()],
            &["generation", "1"],
        ],
        &serde_json::to_string(&http_msg).expect("json"),
    );
    let body_bytes = serde_json::to_vec(&http_instr).expect("body");
    let http_url = format!("https://{host}/events");
    let nip98 = crate::nip98::nip98_header(&http_author, &http_url, &body_bytes).expect("nip98");
    let http_token = mint_login(&http_author, None);
    let http_req = Request::builder()
        .method("POST")
        .uri("/events")
        .header("host", &host)
        .header("content-type", "application/json")
        .header("authorization", nip98)
        .header("nostr-federated-identity", format!("Bearer {http_token}"))
        .header("x-auth-tag", r#"["auth","not-a-valid-owner","","bad-sig"]"#)
        .body(Body::from(body_bytes))
        .expect("http req");
    let router2 = router.clone();
    let http_resp = router.oneshot(http_req).await.expect("oneshot");
    assert_eq!(
        http_resp.status(),
        StatusCode::OK,
        "unverified x-auth-tag must not cause a false refusal on POST /events"
    );
    let resp_bytes = axum::body::to_bytes(http_resp.into_body(), 4096)
        .await
        .expect("resp bytes");
    let resp_json: serde_json::Value = serde_json::from_slice(&resp_bytes).expect("resp json");
    assert_eq!(
        resp_json["accepted"], true,
        "POST /events response must accept: {resp_json}"
    );

    // 4. HTTP `POST /events` for a NIP-FI deferred action fenced by a durable
    //    disconnect record MUST return exact `403`, `text/plain`, body
    //    `"authorization denied\n"` (NIP-FI.md), not `400` JSON.
    let (rec_secs, rec_nanos) = b.f.state.db.storage_clock_now().await.expect("clock");
    sqlx::query(
        "INSERT INTO nip_fi_disconnects \
         (mode, issuer, target_pubkey, is_active, revoke_through, recorded_at_secs, recorded_at_nanos, \
          until_secs, until_nanos, retain_until_secs) \
         VALUES ('enforce', $1, $2, true, NULL, $3, $4, $5, 0, $6)",
    )
    .bind(&issuer)
    .bind(http_author.public_key().to_bytes().as_slice())
    .bind(rec_secs)
    .bind(rec_nanos)
    .bind(rec_secs + 300)
    .bind(rec_secs + 3600)
    .execute(b.f.state.db.pool())
    .await
    .expect("seed durable disconnect record");

    let http_instr2 = signed(
        &http_author,
        KIND_SCHEDULE_INSTRUCTION,
        now,
        &[
            &["d", &new_address()],
            &["not_before", &due.to_string()],
            &["generation", "1"],
        ],
        &serde_json::to_string(&http_msg).expect("json"),
    );
    let body_bytes2 = serde_json::to_vec(&http_instr2).expect("body2");
    let nip98_2 = crate::nip98::nip98_header(&http_author, &http_url, &body_bytes2).expect("nip98");
    let http_req2 = Request::builder()
        .method("POST")
        .uri("/events")
        .header("host", &host)
        .header("content-type", "application/json")
        .header("authorization", nip98_2)
        .header("nostr-federated-identity", format!("Bearer {http_token}"))
        .body(Body::from(body_bytes2))
        .expect("http req2");
    let http_resp2 = router2.oneshot(http_req2).await.expect("oneshot2");
    assert_eq!(
        http_resp2.status(),
        StatusCode::FORBIDDEN,
        "fenced NIP-FI deferred action over HTTP must return 403, not 400"
    );
    assert!(
        http_resp2
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/plain")),
        "403 denial must be text/plain"
    );
    let resp_bytes2 = axum::body::to_bytes(http_resp2.into_body(), 1024)
        .await
        .expect("resp bytes2");
    assert_eq!(&resp_bytes2[..], b"authorization denied\n");

    server.abort();
}
