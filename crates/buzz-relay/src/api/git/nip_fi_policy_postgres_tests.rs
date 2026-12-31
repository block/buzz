//! PostgreSQL-backed policy and conformance trace-replay tests for Git Smart
//! HTTP under NIP-FI Enforce mode.
//!
//! Exercises the full `crate::router::build_router` stack (outer NIP-FI
//! assertion guard -> `GitAuth` -> `authorize_git_read` -> manifest
//! advertisement) with a loopback in-memory S3 stub so authorized requests
//! return HTTP 200 and unauthorized repo reads return HTTP 404 from the
//! authority door.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use axum::{
    body::{to_bytes, Body},
    extract::{Path as AxumPath, State},
    http::{header, Request, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use base64::Engine as _;
use buzz_auth::{
    AssertionKeySet, DenyEntry, FederatedAssertionVerifier, FreshnessClass, IssuerCapacity,
    IssuerPolicy, IssuerRegistry, JwksSourceContract, NipFiDenyMap, NipFiMode,
    StaticIssuerKeySource, TokenClass, VerifyAssertion, CLIENT_ATTACHED_HEADER,
};
use buzz_conformance::git_auth::{check_git_auth, GitAuthRecord, GitService};
use buzz_core::governance::RepoCoordinate;
use buzz_db::Scope;
use jsonwebtoken::{jwk::JwkSet, Algorithm, EncodingKey};
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use tower::ServiceExt as _;

use crate::api::git::authority::test_grants;
use crate::api::git::manifest::{Manifest, MANIFEST_VERSION};
use crate::api::git::store::GitStore;
use crate::conformance::open_git_auth_jsonl_sink;
use crate::nip_fi_config::NipFiCommunities;
use crate::state::AppState;

const TEST_ISSUER: &str = "https://git-policy-test.issuer.invalid";
const TEST_AUDIENCE: &str = "https://git-policy-test.relay.invalid";
const TEST_KID: &str = "git-policy-test-key-1";
const TEST_EC_PEM: &str = concat!(
    "-----BEGIN PRIVATE KEY-----\n", // sadscan:disable kingfisher.privkey.2 -- test-only ES256 fixture
    "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgcnxDM4EiirH9dHUE\n",
    "WZc759TX4s5PAn8kO5ovXSnGxCWhRANCAARFb6ZnsfkqOOXyEhj3KBQphGKF4vTa\n",
    "zhebbavbZ1ZoklqkF1cGg+jTO7rONAVEzXvXUWtV6CdDV+rybiVmFP2w\n",
    "-----END PRIVATE KEY-----\n",
);

struct FakeS3 {
    endpoint: String,
    _task: tokio::task::JoinHandle<()>,
}

type FakeS3Objects = Arc<Mutex<HashMap<String, Vec<u8>>>>;

async fn start_fake_s3() -> FakeS3 {
    let objects: FakeS3Objects = Arc::new(Mutex::new(HashMap::new()));

    async fn get_obj(
        State(store): State<FakeS3Objects>,
        AxumPath((bucket, key)): AxumPath<(String, String)>,
    ) -> axum::response::Response {
        let full = format!("{bucket}/{key}");
        let guard = store.lock().unwrap();
        match guard.get(&full) {
            Some(bytes) => (StatusCode::OK, bytes.clone()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn put_obj(
        State(store): State<FakeS3Objects>,
        AxumPath((bucket, key)): AxumPath<(String, String)>,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        let full = format!("{bucket}/{key}");
        store.lock().unwrap().insert(full, body.to_vec());
        (StatusCode::OK, [(header::ETAG, "\"fake-etag\"")]).into_response()
    }

    let app = Router::new()
        .route("/{bucket}/{*key}", get(get_obj).put(put_obj))
        .with_state(objects);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake S3 listener");
    let addr = listener.local_addr().expect("fake S3 local_addr");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    FakeS3 {
        endpoint: format!("http://{addr}"),
        _task: task,
    }
}

struct Fixture {
    state: Arc<AppState>,
    router: Router,
    deny_map: Arc<NipFiDenyMap>,
    records: Arc<Mutex<Vec<GitAuthRecord>>>,
    host: String,
    community: buzz_core::CommunityId,
    channel: uuid::Uuid,
    owner_keys: Keys,
    member_keys: Keys,
    enc_key: EncodingKey,
    _fake_s3: FakeS3,
}

impl Fixture {
    async fn build(
        host: String,
        git_legacy_root_proofs: bool,
        visibility: buzz_db::channel::ChannelVisibility,
    ) -> Self {
        Self::with_mode(host, git_legacy_root_proofs, visibility, NipFiMode::Enforce).await
    }

    async fn with_mode(
        host: String,
        git_legacy_root_proofs: bool,
        visibility: buzz_db::channel::ChannelVisibility,
        mode: NipFiMode,
    ) -> Self {
        let fake_s3 = start_fake_s3().await;

        let mut config = crate::config::Config::for_test();
        config.database_url = crate::test_support::database_url();
        config.redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        config.relay_url = format!("wss://{host}");
        config.require_auth_token = true;
        config.require_relay_membership = false;
        config.git_legacy_root_proofs = git_legacy_root_proofs;
        config.nip_fi.mode = mode;
        if mode.enforces() {
            config.nip_fi.communities =
                NipFiCommunities::for_test_any_host(TEST_AUDIENCE, &[TEST_ISSUER]);
        }

        let pool = sqlx::PgPool::connect(&config.database_url)
            .await
            .expect("local Postgres reachable");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");

        let (mut state, _audit_shutdown) = AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );

        state.git_store = GitStore::new(
            &fake_s3.endpoint,
            "test-access",
            "test-secret",
            "git-test",
            "us-east-1",
            buzz_media::config::S3AddressingStyle::Path,
        )
        .expect("git store");

        let jwks: JwkSet = serde_json::from_value(serde_json::json!({
            "keys": [{
                "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256",
                "kid": TEST_KID,
                "x": "RW-mZ7H5Kjjl8hIY9ygUKYRiheL02s4Xm22r22dWaJI",
                "y": "WqQXVwaD6NM7us40BUTNe9dRa1XoJ0NX6vJuJWYU_bA"
            }]
        }))
        .expect("valid test JWKS");
        let hard_deadline = chrono::Utc::now() + chrono::Duration::seconds(3600);
        let key_set = AssertionKeySet::new_for_test(TEST_ISSUER.to_owned(), 1, jwks, hard_deadline)
            .expect("valid test key set");
        let jwks_contract =
            JwksSourceContract::new(format!("{TEST_ISSUER}/.well-known/jwks.json"), 300, 3600)
                .expect("valid jwks contract");
        let policy = IssuerPolicy::new(
            TEST_ISSUER.to_owned(),
            vec![TEST_AUDIENCE.to_owned()],
            TokenClass::DedicatedNipFi,
            FreshnessClass::OfflineJwt,
            vec![Algorithm::ES256],
            60,
            3600,
            None,
            jwks_contract,
        )
        .expect("valid issuer policy");
        let mut registry = IssuerRegistry::new();
        registry.insert(policy);
        let verifier: Arc<dyn VerifyAssertion> = Arc::new(FederatedAssertionVerifier::new(
            registry,
            StaticIssuerKeySource::new([key_set]),
        ));
        state.nip_fi_verifier = Some(verifier);

        let deny_map = Arc::new(NipFiDenyMap::new(
            64,
            vec![IssuerCapacity {
                issuer: TEST_ISSUER.to_owned(),
                capacity: 64,
            }],
        ));
        state.nip_fi_deny_map = Some(Arc::clone(&deny_map));

        let records: Arc<Mutex<Vec<GitAuthRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_records = Arc::clone(&records);
        state.git_auth_tracer = Some(Arc::new(move |record| {
            sink_records.lock().unwrap().push(record);
        }));

        let state = Arc::new(state);
        let normalized_host = buzz_core::normalize_host(&host);
        let owner_keys = Keys::generate();
        let community = if mode.is_off() {
            let buzz_db::CreateCommunityWithOwnerResult::Created(row) = state
                .db
                .create_community_with_owner(
                    Scope::Fleet,
                    &normalized_host,
                    &owner_keys.public_key().to_hex(),
                    &Keys::generate(),
                )
                .await
                .unwrap()
                .outcome
            else {
                panic!("expected fresh community")
            };
            row.id
        } else {
            state
                .db
                .ensure_configured_community(Scope::Fleet, &normalized_host)
                .await
                .expect("ensure community")
                .id
        };
        let member_keys = Keys::generate();
        let owner_bytes = owner_keys.public_key().to_bytes().to_vec();
        let member_bytes = member_keys.public_key().to_bytes().to_vec();
        state
            .db
            .ensure_user(Scope::Home(community), &owner_bytes)
            .await
            .expect("ensure owner");
        state
            .db
            .ensure_user(Scope::Home(community), &member_bytes)
            .await
            .expect("ensure member");

        let channel = uuid::Uuid::new_v4();
        state
            .db
            .create_channel_with_id(
                Scope::Channel(community, channel),
                &format!("git-fi-{}", channel.simple()),
                buzz_db::channel::ChannelType::Stream,
                visibility,
                None,
                &owner_bytes,
                None,
            )
            .await
            .expect("create channel");
        state
            .db
            .add_member(
                Scope::Channel(community, channel),
                &owner_bytes,
                buzz_core::channel::MemberRole::Owner,
                None,
            )
            .await
            .expect("add owner");
        state
            .db
            .add_member(
                Scope::Channel(community, channel),
                &member_bytes,
                buzz_core::channel::MemberRole::Member,
                Some(&owner_bytes),
            )
            .await
            .expect("add member");

        let enc_key = EncodingKey::from_ec_pem(TEST_EC_PEM.as_bytes()).expect("valid EC PEM");
        let router = crate::router::build_router(Arc::clone(&state));

        Self {
            state,
            router,
            deny_map,
            records,
            host: normalized_host,
            community,
            channel,
            owner_keys,
            member_keys,
            enc_key,
            _fake_s3: fake_s3,
        }
    }

    async fn seed_repo(&self, repo_name: &str) -> RepoCoordinate {
        let owner_hex = self.owner_keys.public_key().to_hex();
        self.state
            .db
            .reserve_repo_name(Scope::Home(self.community), repo_name, &owner_hex)
            .await
            .expect("reserve repo name");

        let announcement = EventBuilder::new(Kind::Custom(30617), "")
            .tags([
                Tag::parse(["d", repo_name]).unwrap(),
                Tag::parse(["buzz-channel", &self.channel.to_string()]).unwrap(),
            ])
            .sign_with_keys(&self.owner_keys)
            .expect("sign 30617");
        self.state
            .db
            .insert_event(Scope::Home(self.community), &announcement)
            .await
            .expect("insert 30617");

        let manifest = Manifest {
            version: MANIFEST_VERSION,
            head: "refs/heads/main".to_string(),
            refs: BTreeMap::new(),
            packs: Vec::new(),
            parent: None,
            published_at: None,
        };
        let bytes = manifest
            .canonical_bytes()
            .expect("manifest canonical bytes");
        let key = self
            .state
            .git_store
            .put_manifest(&bytes)
            .await
            .expect("put manifest");
        let digest = key
            .strip_prefix("manifests/")
            .expect("manifests/ prefix")
            .to_string();

        sqlx::query(
            "UPDATE git_repo_names SET manifest = $1 \
             WHERE community_id = $2 AND repo_id = $3",
        )
        .bind(&digest)
        .bind(self.community.as_uuid())
        .bind(repo_name)
        .execute(self.state.db.pool())
        .await
        .expect("set manifest digest");

        RepoCoordinate {
            owner: owner_hex,
            name: repo_name.to_string(),
        }
    }

    fn sign_assertion(&self, pubkey_hex: &str, exp_offset_secs: i64) -> String {
        let now = chrono::Utc::now().timestamp();
        let mut header = jsonwebtoken::Header::new(Algorithm::ES256);
        header.kid = Some(TEST_KID.to_string());
        header.typ = Some("nip-fi+jwt".to_string());
        let claims = serde_json::json!({
            "iss": TEST_ISSUER,
            "sub": format!("user-{pubkey_hex}"),
            "aud": TEST_AUDIENCE,
            "iat": now - 10,
            "exp": now + exp_offset_secs,
            "jti": uuid::Uuid::new_v4().to_string(),
            "nostr_pubkey": pubkey_hex,
        });
        let jwt = jsonwebtoken::encode(&header, &claims, &self.enc_key).expect("encode assertion");
        format!("Bearer {jwt}")
    }

    fn sign_nip98(signer: &Keys, url: &str, method: &str) -> (String, Event) {
        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags([
                Tag::parse(["u", url]).unwrap(),
                Tag::parse(["method", method]).unwrap(),
                // Like the carriers, distinguish identical requests signed in the same second.
                Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
            ])
            .sign_with_keys(signer)
            .expect("sign nip98");
        let token = format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_vec(&event).expect("serialize nip98"))
        );
        (token, event)
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        host_header: Option<&str>,
        authorization: Option<&str>,
        assertion: Option<&str>,
    ) -> (StatusCode, Vec<u8>) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, host_header.unwrap_or(&self.host));
        if let Some(auth) = authorization {
            builder = builder.header(header::AUTHORIZATION, auth);
        }
        if let Some(fi) = assertion {
            builder = builder.header(CLIENT_ATTACHED_HEADER, fi);
        }
        let req = builder.body(Body::empty()).expect("build request");
        let resp = self
            .router
            .clone()
            .oneshot(req)
            .await
            .expect("router oneshot");
        let status = resp.status();
        let body = to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("read body")
            .to_vec();
        (status, body)
    }

    fn take_records(&self) -> Vec<GitAuthRecord> {
        std::mem::take(&mut *self.records.lock().unwrap())
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn enforce_strict_and_compat_service_method_repo_binding() {
    // ── Strict Enforce (`git_legacy_root_proofs = false`) ────────────────────
    let strict_host = format!("git-strict-{}.example", uuid::Uuid::new_v4().simple());
    let strict = Fixture::build(
        strict_host.clone(),
        false,
        buzz_db::channel::ChannelVisibility::Open,
    )
    .await;
    let repo_a = strict.seed_repo("alpha").await;
    let repo_b = strict.seed_repo("beta").await;

    let member_hex = strict.member_keys.public_key().to_hex();
    let fi = strict.sign_assertion(&member_hex, 300);

    let up_info_uri = format!(
        "/git/{}/{}/info/refs?service=git-upload-pack",
        repo_a.owner, repo_a.name
    );
    let rp_info_uri = format!(
        "/git/{}/{}/info/refs?service=git-receive-pack",
        repo_a.owner, repo_a.name
    );
    let up_info_url = format!("https://{strict_host}{up_info_uri}");
    let rp_info_url = format!("https://{strict_host}{rp_info_uri}");
    let legacy_root_url = format!("https://{strict_host}/git/{}/{}", repo_a.owner, repo_a.name);

    let (up_tok, _) = Fixture::sign_nip98(&strict.member_keys, &up_info_url, "GET");
    let (rp_tok, _) = Fixture::sign_nip98(&strict.member_keys, &rp_info_url, "GET");
    let (legacy_tok, _) = Fixture::sign_nip98(&strict.member_keys, &legacy_root_url, "GET");

    // Exact upload-pack and receive-pack discovery proofs succeed.
    let (s, _) = strict
        .send("GET", &up_info_uri, None, Some(&up_tok), Some(&fi))
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "exact upload-pack info/refs must succeed"
    );

    let (status, body) = strict
        .send("GET", &up_info_uri, None, Some(&up_tok), Some(&fi))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "reused exact proof");
    assert_eq!(body, b"evidence rejected\n");

    let (s, _) = strict
        .send("GET", &rp_info_uri, None, Some(&rp_tok), Some(&fi))
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "exact receive-pack info/refs must succeed"
    );

    // Read-only upload-pack proof MUST NOT authorize receive-pack discovery or RPC.
    for (method, uri, label) in [
        (
            "GET",
            rp_info_uri.as_str(),
            "upload-pack proof on receive-pack info/refs",
        ),
        (
            "POST",
            &format!("/git/{}/{}/git-receive-pack", repo_a.owner, repo_a.name),
            "upload-pack info/refs proof on receive-pack RPC",
        ),
        (
            "POST",
            &format!("/git/{}/{}/git-upload-pack", repo_a.owner, repo_a.name),
            "GET info/refs proof on POST upload-pack RPC",
        ),
        (
            "GET",
            &format!(
                "/git/{}/{}/info/refs?service=git-upload-pack",
                repo_b.owner, repo_b.name
            ),
            "repo alpha proof on repo beta",
        ),
        (
            "GET",
            &format!(
                "/git/{}/{}/info/refs?service=git-upload-pack&service=git-receive-pack",
                repo_a.owner, repo_a.name
            ),
            "HPP duplicate service query",
        ),
        (
            "GET",
            &format!(
                "/git/{}/{}.git.git/info/refs?service=git-upload-pack",
                repo_a.owner, repo_a.name
            ),
            "double .git.git suffix",
        ),
    ] {
        let (s, body) = strict
            .send(method, uri, None, Some(&up_tok), Some(&fi))
            .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{label} must be 403");
        assert_eq!(
            body.as_slice(),
            b"evidence rejected\n",
            "{label} must preserve [FI-TRACE-DENIAL-ORACLE] exact bytes"
        );
    }

    // Legacy repo-root proof is rejected under strict Enforce.
    let (s, body) = strict
        .send("GET", &up_info_uri, None, Some(&legacy_tok), Some(&fi))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body.as_slice(), b"evidence rejected\n");

    // ── Compat Enforce (`git_legacy_root_proofs = true`, release default) ────
    let compat_host = format!("git-compat-{}.example", uuid::Uuid::new_v4().simple());
    let compat = Fixture::build(
        compat_host.clone(),
        true,
        buzz_db::channel::ChannelVisibility::Open,
    )
    .await;
    let compat_repo = compat.seed_repo("alpha").await;
    let compat_member_hex = compat.member_keys.public_key().to_hex();
    let compat_fi = compat.sign_assertion(&compat_member_hex, 300);

    let compat_up_uri = format!(
        "/git/{}/{}/info/refs?service=git-upload-pack",
        compat_repo.owner, compat_repo.name
    );
    let compat_rp_uri = format!(
        "/git/{}/{}/info/refs?service=git-receive-pack",
        compat_repo.owner, compat_repo.name
    );
    let (compat_up_tok, _) = Fixture::sign_nip98(
        &compat.member_keys,
        &format!("https://{compat_host}{compat_up_uri}"),
        "GET",
    );
    let (compat_legacy_tok, _) = Fixture::sign_nip98(
        &compat.member_keys,
        &format!(
            "https://{compat_host}/git/{}/{}",
            compat_repo.owner, compat_repo.name
        ),
        "GET",
    );

    // Exact proof and legacy repo-root proof both succeed when compat is on.
    let (s, _) = compat
        .send(
            "GET",
            &compat_up_uri,
            None,
            Some(&compat_up_tok),
            Some(&compat_fi),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "compat Enforce accepts exact proof");

    let (status, body) = compat
        .send(
            "GET",
            &compat_up_uri,
            None,
            Some(&compat_up_tok),
            Some(&compat_fi),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "reused exact proof");
    assert_eq!(body, b"evidence rejected\n");

    let (s, _) = compat
        .send(
            "GET",
            &compat_up_uri,
            None,
            Some(&compat_legacy_tok),
            Some(&compat_fi),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "compat Enforce accepts legacy repo-root proof"
    );

    // Even in compat Enforce, an exact upload-pack proof never authorizes receive-pack.
    let (s, body) = compat
        .send(
            "GET",
            &compat_rp_uri,
            None,
            Some(&compat_up_tok),
            Some(&compat_fi),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body.as_slice(), b"evidence rejected\n");

    let (status, _) = compat
        .send(
            "GET",
            &compat_up_uri,
            None,
            Some(&compat_legacy_tok),
            Some(&compat_fi),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "root proof is reusable in compatibility mode"
    );

    // Plain legacy client without FI assertion is refused with exact 401 oracle bytes.
    let (s, body) = compat
        .send("GET", &compat_up_uri, None, Some(&compat_legacy_tok), None)
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(body.as_slice(), b"authentication required\n");
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn enforce_mid_invocation_expiry_refresh_pairing_and_deny_map() {
    let host = format!("git-lapse-{}.example", uuid::Uuid::new_v4().simple());
    let f = Fixture::build(
        host.clone(),
        false,
        buzz_db::channel::ChannelVisibility::Open,
    )
    .await;
    let repo = f.seed_repo("widgets").await;
    let member_hex = f.member_keys.public_key().to_hex();
    let other_keys = Keys::generate();
    let other_hex = other_keys.public_key().to_hex();

    let canonical_root = format!("https://{host}/git/{}/{}", repo.owner, repo.name);
    let uri = format!(
        "/git/{}/{}/info/refs?service=git-upload-pack",
        repo.owner, repo.name
    );
    let exact_url = format!("https://{host}{uri}");

    let mut provider = Vec::new();

    // 1. Fresh assertion + fresh NIP-98 -> 200 OK.
    let (tok1, ev1) = Fixture::sign_nip98(&f.member_keys, &exact_url, "GET");
    provider.push(GitAuthRecord::Issued {
        event_id: ev1.id.to_hex(),
        scope_repo: canonical_root.clone(),
        scope_op: GitService::UploadPack,
    });
    let fi_valid = f.sign_assertion(&member_hex, 300);
    let (s, _) = f
        .send("GET", &uri, None, Some(&tok1), Some(&fi_valid))
        .await;
    assert_eq!(s, StatusCode::OK);

    // 2. Mid-invocation expired assertion (exp = now - 120, outside 60s skew) ->
    //    caught by outer `nip_fi_assertion_guard`, MUST return 403 and STILL emit trace records.
    let (tok2, _) = Fixture::sign_nip98(&f.member_keys, &exact_url, "GET");
    let fi_expired = f.sign_assertion(&member_hex, -120);
    let (s, body) = f
        .send("GET", &uri, None, Some(&tok2), Some(&fi_expired))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body.as_slice(), b"evidence rejected\n");

    // 3. Refreshed assertion + new exact NIP-98 -> 200 OK.
    let (tok3, ev3) = Fixture::sign_nip98(&f.member_keys, &exact_url, "GET");
    provider.push(GitAuthRecord::Issued {
        event_id: ev3.id.to_hex(),
        scope_repo: canonical_root.clone(),
        scope_op: GitService::UploadPack,
    });
    let fi_refreshed = f.sign_assertion(&member_hex, 300);
    let (s, _) = f
        .send("GET", &uri, None, Some(&tok3), Some(&fi_refreshed))
        .await;
    assert_eq!(s, StatusCode::OK);

    // 4. Key-pairing mismatch (FI assertion for other_keys, NIP-98 by member_keys) -> 403.
    let (tok4, _) = Fixture::sign_nip98(&f.member_keys, &exact_url, "GET");
    let fi_other = f.sign_assertion(&other_hex, 300);
    let (s, body) = f
        .send("GET", &uri, None, Some(&tok4), Some(&fi_other))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body.as_slice(), b"authorization denied\n");

    // 5. Deny-map revocation -> 403 `authorization denied\n`.
    let until = chrono::Utc::now() + chrono::Duration::seconds(300);
    f.deny_map.merge_cross_pod_deny(
        TEST_ISSUER,
        &f.member_keys.public_key(),
        DenyEntry::whole_key(until),
        chrono::Utc::now,
    );
    let (tok5, _) = Fixture::sign_nip98(&f.member_keys, &exact_url, "GET");
    let (s, body) = f
        .send("GET", &uri, None, Some(&tok5), Some(&fi_refreshed))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body.as_slice(), b"authorization denied\n");

    // Conformance replay must accept all 5 requests (2 accepted, 3 refused including
    // the middleware-level expiry denial in step 2).
    let relay_records = f.take_records();
    check_git_auth(&provider, &relay_records, 5)
        .expect("check_git_auth must validate all 5 requests including middleware expiry");

    let decisions: Vec<_> = relay_records
        .iter()
        .filter_map(|r| match r {
            GitAuthRecord::Decision { decision, .. } => Some(decision),
            _ => None,
        })
        .collect();
    assert_eq!(decisions.len(), 5);
    assert!(decisions[0].proofs_accepted);
    assert!(!decisions[1].proofs_accepted);
    assert!(!decisions[1].fi_ok);
    assert!(decisions[2].proofs_accepted);
    assert!(!decisions[3].proofs_accepted);
    assert!(decisions[3].nip98_ok);
    assert!(!decisions[3].fi_ok);
    assert!(!decisions[4].proofs_accepted);
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn enforce_preserves_authority_door_for_member_grantee_and_outsider() {
    let host = format!("git-authz-{}.example", uuid::Uuid::new_v4().simple());
    let f = Fixture::build(
        host.clone(),
        false,
        buzz_db::channel::ChannelVisibility::Private,
    )
    .await;
    let repo_a = f.seed_repo("granted").await;
    let repo_b = f.seed_repo("other").await;

    // Agent is NOT a channel member; register its owner and give it a repo-scoped grant on repo_a only.
    let agent_keys = Keys::generate();
    let outsider_keys = Keys::generate();
    let agent_bytes = agent_keys.public_key().to_bytes().to_vec();
    let outsider_bytes = outsider_keys.public_key().to_bytes().to_vec();
    f.state
        .db
        .ensure_user(Scope::Home(f.community), &agent_bytes)
        .await
        .expect("ensure agent");
    f.state
        .db
        .ensure_user(Scope::Home(f.community), &outsider_bytes)
        .await
        .expect("ensure outsider");
    assert!(
        f.state
            .db
            .set_agent_owner(
                Scope::Home(f.community),
                &agent_bytes,
                f.owner_keys.public_key().as_bytes(),
            )
            .await
            .expect("set agent owner"),
        "agent owner must be recorded"
    );
    test_grants::give(
        f.state.db.pool(),
        f.community,
        f.owner_keys.public_key().as_bytes(),
        &agent_bytes,
        Some(&repo_a),
        "push",
        Some(600),
    )
    .await;

    let uri_a = format!(
        "/git/{}/{}/info/refs?service=git-upload-pack",
        repo_a.owner, repo_a.name
    );
    let uri_b = format!(
        "/git/{}/{}/info/refs?service=git-upload-pack",
        repo_b.owner, repo_b.name
    );
    let url_a = format!("https://{host}{uri_a}");
    let url_b = format!("https://{host}{uri_b}");

    // 1. Channel member without any grant succeeds on repo_a.
    let member_fi = f.sign_assertion(&f.member_keys.public_key().to_hex(), 300);
    let (member_tok, _) = Fixture::sign_nip98(&f.member_keys, &url_a, "GET");
    let (s, _) = f
        .send("GET", &uri_a, None, Some(&member_tok), Some(&member_fi))
        .await;
    assert_eq!(s, StatusCode::OK, "member with no grant must succeed");

    // 2. Grantee agent without channel membership succeeds on granted repo_a.
    let agent_fi = f.sign_assertion(&agent_keys.public_key().to_hex(), 300);
    let (agent_tok_a, _) = Fixture::sign_nip98(&agent_keys, &url_a, "GET");
    let (s, _) = f
        .send("GET", &uri_a, None, Some(&agent_tok_a), Some(&agent_fi))
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "grantee agent without membership must succeed on granted repo"
    );

    // 3. Same grantee agent on ungranted repo_b: ingress proofs pass (`proofs_accepted: true`),
    //    then the authority door returns 404 `repository not found`.
    let (agent_tok_b, _) = Fixture::sign_nip98(&agent_keys, &url_b, "GET");
    let (s, body) = f
        .send("GET", &uri_b, None, Some(&agent_tok_b), Some(&agent_fi))
        .await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "grantee agent must be denied on ungranted repo"
    );
    assert_eq!(body.as_slice(), b"repository not found");

    // 4. Outsider (no membership, no grant) on repo_a: proofs pass, authority door returns 404.
    let outsider_fi = f.sign_assertion(&outsider_keys.public_key().to_hex(), 300);
    let (outsider_tok, _) = Fixture::sign_nip98(&outsider_keys, &url_a, "GET");
    let (s, body) = f
        .send("GET", &uri_a, None, Some(&outsider_tok), Some(&outsider_fi))
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(body.as_slice(), b"repository not found");

    // All 4 requests carried valid paired proofs, so all 4 trace decisions report `proofs_accepted: true`.
    let records = f.take_records();
    let accepted_count = records
        .iter()
        .filter(|r| {
            matches!(
                r,
                GitAuthRecord::Decision { decision, .. } if decision.proofs_accepted
            )
        })
        .count();
    assert_eq!(accepted_count, 4);
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn enforce_live_trace_replay_canonicalization_and_negative_controls() {
    // Shared canonicalization fixture aligned with Desktop's `git_scope`:
    // community host `relay.example`, inbound `Host: Relay.Example:443`,
    // `.git`-suffixed path `widgets.git` -> exact `.git` signed on normalized
    // origin while trace emits suffix-free `https://relay.example/git/<owner>/widgets`.
    let base_host = format!("relay-{}.example", uuid::Uuid::new_v4().simple());
    let mixed_host_header = format!("{}:443", base_host.to_ascii_uppercase());
    let mut f = Fixture::build(
        base_host.clone(),
        false,
        buzz_db::channel::ChannelVisibility::Open,
    )
    .await;

    // Wire the production JSONL sink onto a fresh temp file so we also exercise
    // `open_git_auth_jsonl_sink` (create_new + 0o600 + JSONL serialization).
    let tmp = tempfile::tempdir().expect("tempdir");
    let trace_path = tmp.path().join("relay-git-auth.jsonl");
    let jsonl_sink = open_git_auth_jsonl_sink(&trace_path).expect("open jsonl sink");
    assert!(
        open_git_auth_jsonl_sink(&trace_path).is_err(),
        "open_git_auth_jsonl_sink must refuse to overwrite an existing file"
    );
    let mut state_clone = (*f.state).clone();
    state_clone.git_auth_tracer = Some(jsonl_sink);
    f.state = Arc::new(state_clone);
    f.router = crate::router::build_router(Arc::clone(&f.state));

    let repo = f.seed_repo("widgets").await;
    let member_hex = f.member_keys.public_key().to_hex();
    let fi = f.sign_assertion(&member_hex, 300);

    let uri_dot_git = format!(
        "/git/{}/{}.git/info/refs?service=git-upload-pack",
        repo.owner, repo.name
    );
    let signed_exact_dot_git = format!("https://{base_host}{uri_dot_git}");
    let canonical_root = format!("https://{base_host}/git/{}/{}", repo.owner, repo.name);

    let (tok, ev) = Fixture::sign_nip98(&f.member_keys, &signed_exact_dot_git, "GET");
    let (s, _) = f
        .send(
            "GET",
            &uri_dot_git,
            Some(&mixed_host_header),
            Some(&tok),
            Some(&fi),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "mixed-case Host:443 + .git suffix with exact .git proof must succeed"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&trace_path)
            .expect("trace metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "trace file must be owner-read/write only");
    }

    let raw = std::fs::read_to_string(&trace_path).expect("read jsonl trace");
    let relay_records: Vec<GitAuthRecord> = raw
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse GitAuthRecord JSONL"))
        .collect();

    let provider = vec![GitAuthRecord::Issued {
        event_id: ev.id.to_hex(),
        scope_repo: canonical_root.clone(),
        scope_op: GitService::UploadPack,
    }];

    check_git_auth(&provider, &relay_records, 1)
        .expect("JSONL relay trace must pass check_git_auth");

    // Verify independent provenance fields on the serialized Decision.
    let decision = relay_records
        .iter()
        .find_map(|r| match r {
            GitAuthRecord::Decision { decision, .. } => Some(decision),
            _ => None,
        })
        .expect("decision record");
    assert_eq!(decision.repo.as_deref(), Some(canonical_root.as_str()));
    assert_eq!(decision.service, Some(GitService::UploadPack));
    assert!(decision.nip98_ok);
    assert!(decision.fi_ok);
    assert!(decision.proofs_accepted);
    assert_eq!(decision.nip98_pubkey.as_deref(), Some(member_hex.as_str()));
    assert_eq!(decision.fi_pubkey.as_deref(), Some(member_hex.as_str()));

    // Negative control 1: mutating fi_pubkey causes check_git_auth to fail.
    let mut bad_fi_subject: Vec<GitAuthRecord> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for rec in &mut bad_fi_subject {
        if let GitAuthRecord::Decision { decision, .. } = rec {
            decision.fi_pubkey = Some("b".repeat(64));
        }
    }
    assert_eq!(
        check_git_auth(&provider, &bad_fi_subject, 1),
        Err("FI subject differs from NIP-98 signer")
    );

    // Negative control 2: dropping the Decision causes check_git_auth to fail.
    let begin_only: Vec<GitAuthRecord> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|r| matches!(r, GitAuthRecord::Begin { .. }))
        .collect();
    assert_eq!(
        check_git_auth(&provider, &begin_only, 1),
        Err("missing decision")
    );

    // Negative control 3: replaying the same accepted event_id fails.
    let mut duplicated: Vec<GitAuthRecord> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let second_id = "req-replay-2".to_string();
    duplicated.push(GitAuthRecord::Begin {
        request_id: second_id.clone(),
    });
    if let Some(GitAuthRecord::Decision { decision, .. }) = relay_records.last() {
        let cloned: buzz_conformance::git_auth::GitAuthDecision =
            serde_json::from_value(serde_json::to_value(decision).unwrap()).unwrap();
        duplicated.push(GitAuthRecord::Decision {
            request_id: second_id,
            decision: cloned,
        });
    }
    assert_eq!(
        check_git_auth(&provider, &duplicated, 2),
        Err("accepted proof reused")
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn strict_virtual_allowlist_with_jwt_off_requires_exact_git_proof() {
    let host = format!("git-virtual-{}.example", uuid::Uuid::new_v4().simple());
    let f = Fixture::with_mode(
        host.clone(),
        false,
        buzz_db::channel::ChannelVisibility::Open,
        NipFiMode::Off,
    )
    .await;
    let repo = f.seed_repo("virtual").await;
    let now = chrono::Utc::now().timestamp() as u64;
    let scope = Scope::Home(f.community);
    f.state
        .db
        .set_nip_fi_allowlist_enabled(scope.clone(), &host, true)
        .await
        .unwrap();
    let (_, outcome) = f
        .state
        .db
        .mutate_nip_fi_allowlist(
            scope,
            f.owner_keys.public_key().as_bytes(),
            f.member_keys.public_key().as_bytes(),
            &[1; 32],
            now,
            true,
        )
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Applied { .. }
    ));
    let origin = format!("https://{host}");
    let assertion =
        buzz_auth::build_self_virtual_assertion_event(&f.member_keys, &origin, now, now + 60)
            .unwrap();
    let evidence = buzz_auth::encode_virtual_assertion_header(&assertion).unwrap();
    let root = format!("/git/{}/{}", repo.owner, repo.name);
    let uri = format!("{root}/info/refs?service=git-upload-pack");
    for (path, expected) in [(&root, StatusCode::FORBIDDEN), (&uri, StatusCode::OK)] {
        let (token, _) = Fixture::sign_nip98(&f.member_keys, &format!("{origin}{path}"), "GET");
        let (status, body) = f
            .send("GET", &uri, None, Some(&token), Some(&evidence))
            .await;
        assert_eq!(status, expected, "{body:?}");
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn off_mode_rejects_reused_exact_git_proof() {
    let host = format!("git-replay-{}.example", uuid::Uuid::new_v4().simple());
    let mut f = Fixture::with_mode(
        host.clone(),
        true,
        buzz_db::channel::ChannelVisibility::Open,
        NipFiMode::Off,
    )
    .await;
    let repo = f.seed_repo("replay").await;
    let uri = format!(
        "/git/{}/{}/info/refs?service=git-upload-pack",
        repo.owner, repo.name
    );
    let url = format!("https://{host}{uri}");
    let (token, _) = Fixture::sign_nip98(&f.member_keys, &url, "GET");
    let (status, _) = f.send("GET", &uri, None, Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = f.send("GET", &uri, None, Some(&token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(String::from_utf8_lossy(&body).contains("NIP-98: replay detected"));
    let (fresh, _) = Fixture::sign_nip98(&f.member_keys, &url, "GET");
    let (status, _) = f.send("GET", &uri, None, Some(&fresh), None).await;
    assert_eq!(status, StatusCode::OK);

    // Model a replay store outage without interrupting other Redis users.
    struct Unavailable;
    impl buzz_auth::Nip98ReplayGuard for Unavailable {
        fn try_mark_in_scope<'a>(
            &'a self,
            _scope: &'a str,
            _event_id: &'a nostr::EventId,
            _ttl_secs: u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>> + Send + 'a>,
        > {
            Box::pin(async { Err(buzz_auth::AuthError::Internal("store offline".into())) })
        }
    }
    Arc::make_mut(&mut f.state).nip98_replay = Arc::new(Unavailable);
    f.router = crate::router::build_router(Arc::clone(&f.state));
    let (token, _) = Fixture::sign_nip98(&f.member_keys, &url, "GET");
    let (status, body) = f.send("GET", &uri, None, Some(&token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(String::from_utf8_lossy(&body).contains("NIP-98: replay check unavailable"));
    let root = format!("https://{host}/git/{}/{}", repo.owner, repo.name);
    let (legacy, _) = Fixture::sign_nip98(&f.member_keys, &root, "GET");
    let (status, _) = f.send("GET", &uri, None, Some(&legacy), None).await;
    assert_eq!(status, StatusCode::OK);
}
