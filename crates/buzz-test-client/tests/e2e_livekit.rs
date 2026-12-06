//! Live gates against the pinned livekit-server (docs/livekit-huddles.md,
//! Verification: System). Every gate asserts its failing control first, so a
//! dead server, a wrong key or revocation switched off fails the run instead
//! of passing it.
//!
//! These gates speak to LiveKit only. They pin the LiveKit behaviour the relay
//! design rests on: tombstones, the seconds unit, the strict cutoff, empty
//! rooms. Gates through the relay's mint live beside them.
//!
//! Requires livekit-server built from the pinned commit (with livekit/livekit#4344)
//! and `token_revocation: {enabled: true}`:
//!
//! ```text
//! livekit-server --dev --bind 127.0.0.1 --config <(printf 'token_revocation:\n  enabled: true\n')
//! cargo test -p buzz-test-client --test e2e_livekit -- --ignored --nocapture
//! ```
//!
//! Relay-wired gates further down also need the relay (`RELAY_HTTP_PORT`,
//! default 3311) with `BUZZ_LIVEKIT_*` on the same server and key, lease 20 s
//! and sweep 5 s. Seats are held over the signal WebSocket alone (no WebRTC).
//!
//! The relay boots its git object-store probe against MinIO; Homebrew MinIO
//! (RELEASE.2025-09-06) answers `If-None-Match: *` PUTs with 404, so with it
//! run the relay with `BUZZ_GIT_CONFORMANCE_PROBE=false`. The compose Silo
//! image needs no flag; use it for the release run.
//!
//! The unreadable-main gate needs the relay's `BUZZ_LIVEKIT_API_URL` to point
//! at a RoomService proxy that answers 503 for the room in `LKPROXY_FAIL`
//! (`LKPROXY_URL`), e.g. `tests/support/lkproxy.py`.
//!
//! Joins are checked through `/rtc/validate`, which runs the same auth
//! middleware (signature, revocation) and room checks as `/rtc` without
//! WebRTC.

// Test code may use the production bans in clippy.toml.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{encode, EncodingKey, Header};
use serde_json::{json, Value};

fn lk_url() -> String {
    std::env::var("LIVEKIT_HTTP_URL").unwrap_or_else(|_| "http://127.0.0.1:7880".into())
}
const KEY: &str = "devkey";
/// The API secret LiveKit and the relay share: `secret` natively, the compose
/// `deploy/livekit/dev.yaml` value under the `huddles` profile.
fn secret() -> String {
    std::env::var("LIVEKIT_API_SECRET").unwrap_or_else(|_| "secret".into())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn room(tag: &str) -> String {
    format!("buzz-e2e-{tag}-{}", uuid::Uuid::new_v4())
}

/// A join token with an explicit `nbf`: the cutoff compares against it.
fn token(video: Value, identity: &str, nbf: i64) -> String {
    let claims = json!({
        "iss": KEY, "sub": identity, "nbf": nbf, "iat": nbf, "exp": now() + 600, "video": video,
    });
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret().as_bytes()),
    )
    .unwrap()
}

fn join_token(room: &str, identity: &str, nbf: i64) -> String {
    token(json!({"roomJoin": true, "room": room}), identity, nbf)
}

/// `Ok(())` when LiveKit would admit the token, else LiveKit's refusal text.
async fn validate(token: &str) -> Result<(), String> {
    let res = reqwest::Client::new()
        // A JWT is base64url and dots, already URL-safe.
        .get(format!("{}/rtc/validate?access_token={token}", lk_url()))
        .send()
        .await
        .expect("livekit-server unreachable");
    let ok = res.status().is_success();
    let body = res.text().await.unwrap();
    if ok {
        Ok(())
    } else {
        Err(body)
    }
}

async fn remove(room: &str, identity: &str, revoke_token_ts: i64) -> Result<(), String> {
    let admin = token(
        json!({"roomAdmin": true, "room": room}),
        "buzz-relay",
        now() - 5,
    );
    let res = reqwest::Client::new()
        .post(format!(
            "{}/twirp/livekit.RoomService/RemoveParticipant",
            lk_url()
        ))
        .bearer_auth(admin)
        .json(&json!({"room": room, "identity": identity, "revoke_token_ts": revoke_token_ts}))
        .send()
        .await
        .expect("livekit-server unreachable");
    let ok = res.status().is_success();
    let body = res.text().await.unwrap();
    if ok {
        Ok(())
    } else {
        Err(body)
    }
}

fn revoked(r: Result<(), String>) -> bool {
    matches!(r, Err(e) if e.contains("revoked"))
}

/// The design's core LiveKit dependency: after a remove with a cutoff, the
/// removed seat's token (and the server's refresh of it) no longer admits.
#[tokio::test]
#[ignore = "requires pinned livekit-server with token_revocation.enabled"]
async fn remove_with_cutoff_revokes_the_seat_token() {
    let r = room("revoke");
    let t = join_token(&r, "pk:adm1", now() - 5);
    validate(&t)
        .await
        .expect("control: the token admits before any remove");

    remove(&r, "pk:adm1", now() + 30).await.unwrap();
    assert!(
        revoked(validate(&t).await),
        "replay after remove must be refused"
    );
    // Revocation is per (room, identity): a neighbour and the same identity in
    // another room are untouched.
    validate(&join_token(&r, "pk:adm2", now()))
        .await
        .expect("other identity admits");
    validate(&join_token(&room("other"), "pk:adm1", now()))
        .await
        .expect("other room admits");
}

/// `now + 30` also refuses a freshly signed token (nbf = now) for that
/// identity, covering a server refresh that lands after the cutoff was set.
/// The control is the same mint against a cutoff of `now`.
#[tokio::test]
#[ignore = "requires pinned livekit-server with token_revocation.enabled"]
async fn future_cutoff_covers_tokens_signed_after_the_remove() {
    let (r0, r30) = (room("cut0"), room("cut30"));
    remove(&r0, "pk:adm", now()).await.unwrap();
    validate(&join_token(&r0, "pk:adm", now()))
        .await
        .expect("control: cutoff=now admits nbf=now");

    remove(&r30, "pk:adm", now() + 30).await.unwrap();
    assert!(revoked(validate(&join_token(&r30, "pk:adm", now())).await));
    validate(&join_token(&r30, "pk:adm", now() + 32))
        .await
        .expect("nbf past the cutoff admits");
}

/// `revoke_token_ts` is seconds. Milliseconds are refused outright, and that
/// refusal is the only signal: the participant is not removed and no
/// tombstone is written. `ts = 0` writes a cutoff of `now` with no leeway,
/// which a token minted in the last minute survives.
#[tokio::test]
#[ignore = "requires pinned livekit-server with token_revocation.enabled"]
async fn revoke_token_ts_is_seconds_and_zero_is_not_a_cutoff() {
    let r = room("units");
    let t = join_token(&r, "pk:adm", now() - 5);

    let ms = remove(&r, "pk:adm", now() * 1000).await;
    assert!(
        matches!(&ms, Err(e) if e.contains("revoke_token_ts")),
        "{ms:?}"
    );
    validate(&t)
        .await
        .expect("a refused ms remove leaves no tombstone");

    let z = room("zero");
    let tz = join_token(&z, "pk:adm", now() - 5);
    // Without ts, an absent participant reports not_found even though the
    // tombstone was written (roomservice.go:268-270); with ts it reports Ok.
    let r0 = remove(&z, "pk:adm", 0).await;
    assert!(matches!(&r0, Err(e) if e.contains("not_found")), "{r0:?}");
    validate(&tz)
        .await
        .expect("ts=0 does not revoke a token minted 5 s ago");

    remove(&r, "pk:adm", now()).await.unwrap();
    assert!(revoked(validate(&t).await), "seconds revoke");
}

/// The comparison is strict: a token whose nbf equals the cutoff second
/// admits; one second later it is refused. A cutoff of `now` therefore misses
/// a token minted in the same second, which is one reason the relay uses
/// `now + 30`.
#[tokio::test]
#[ignore = "requires pinned livekit-server with token_revocation.enabled"]
async fn cutoff_comparison_is_strict() {
    let s = now();
    let (a, b) = (room("eq"), room("gt"));
    remove(&a, "pk:adm", s).await.unwrap();
    remove(&b, "pk:adm", s + 1).await.unwrap();
    validate(&join_token(&a, "pk:adm", s))
        .await
        .expect("nbf == cutoff admits");
    assert!(revoked(validate(&join_token(&b, "pk:adm", s)).await));
}

/// Every Buzz token names its room, and LiveKit's revocation check is skipped
/// for tokens without one (auth.go:114). LiveKit refuses those at join, before
/// revocation matters, whether the room is empty or the claim is absent.
#[tokio::test]
#[ignore = "requires pinned livekit-server with token_revocation.enabled"]
async fn token_without_a_room_is_refused() {
    validate(&join_token(&room("named"), "pk:adm", now() - 5))
        .await
        .expect("control");
    for video in [
        json!({"roomJoin": true, "room": ""}),
        json!({"roomJoin": true}),
    ] {
        let r = validate(&token(video.clone(), "pk:adm", now() - 5)).await;
        assert!(
            matches!(&r, Err(e) if e.contains("no room name")),
            "{video}: {r:?}"
        );
    }
}

/// A token signed with another secret never admits, so a test that passes is
/// talking to a server that checks signatures.
#[tokio::test]
#[ignore = "requires pinned livekit-server with token_revocation.enabled"]
async fn foreign_signature_is_refused() {
    let r = room("sig");
    let claims = json!({"iss": KEY, "sub": "pk:adm", "nbf": now() - 5, "exp": now() + 600,
        "video": {"roomJoin": true, "room": r}});
    let forged = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(b"not-the-secret"),
    )
    .unwrap();
    validate(&join_token(&r, "pk:adm", now() - 5))
        .await
        .expect("control");
    assert!(validate(&forged).await.is_err());
}

/// The relay's startup check (docs/livekit-huddles.md, Revocation): removing
/// an absent probe identity with a cutoff is Ok only when revocation is on.
/// Off, LiveKit reports `not_found` (roomservice.go:265-273). Run against
/// stock `--dev` this gate fails with `not_found`, which is its control.
#[tokio::test]
#[ignore = "requires pinned livekit-server with token_revocation.enabled"]
async fn startup_probe_reports_revocation_on() {
    let r = format!("buzz-e2e:probe:{}", uuid::Uuid::new_v4());
    let probe = remove(&r, "probe", now()).await;
    assert!(probe.is_ok(), "revocation must be on: {probe:?}");
    // The probe creates no room and admits nothing new.
    validate(&join_token(&r, "pk:adm", now() + 2))
        .await
        .expect("other identity admits");
}

// ── Relay-wired gates ────────────────────────────────────────────────────────
//
// These go through the relay's `POST /huddle/{channel}` mint, then judge the
// minted token with LiveKit itself. The relay must run with LiveKit wired to
// the same server and key (`BUZZ_LIVEKIT_*`), under `RELAY_HTTP_URL`
// (default http://127.0.0.1:3311). Two loopback host names are two
// communities (scripts/seed-local-community.sh), so the second host is the
// cross-community control.

use buzz_test_client::loadgen::identity::nip98_header;
use nostr::{EventBuilder, Keys, Kind, Tag};

fn relay_port() -> u16 {
    std::env::var("RELAY_HTTP_PORT").map_or(3311, |p| p.parse().unwrap())
}

/// One client that reaches the relay under either loopback host name.
fn relay_client() -> reqwest::Client {
    let at = std::net::SocketAddr::from(([127, 0, 0, 1], relay_port()));
    reqwest::Client::builder()
        .resolve("localhost", at)
        .build()
        .unwrap()
}

fn base(host: &str) -> String {
    format!("http://{host}:{}", relay_port())
}

/// An open stream channel in `host`'s community, created by `keys`.
async fn channel(host: &str, keys: &Keys) -> String {
    channel_with(host, keys, "private").await
}

async fn channel_with(host: &str, keys: &Keys, visibility: &str) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let tags = [
        ["name", &format!("lk-e2e-{id}")],
        ["channel_type", "stream"],
        ["visibility", visibility],
    ];
    submit(host, keys, 9007, &id, tags).await;
    id
}

/// `keys` adds (9000) or removes (9001) `who` in the 127.0.0.1 channel `ch`.
async fn moderate(keys: &Keys, kind: u16, ch: &str, who: &Keys) {
    submit(
        "127.0.0.1",
        keys,
        kind,
        ch,
        [["p", &who.public_key().to_hex()]],
    )
    .await;
}

async fn submit<const N: usize>(
    host: &str,
    keys: &Keys,
    kind: u16,
    ch: &str,
    tags: [[&str; 2]; N],
) {
    let event = EventBuilder::new(Kind::Custom(kind), "")
        .tags(
            std::iter::once(Tag::parse(["h", ch]).unwrap())
                .chain(tags.map(|t| Tag::parse(t).unwrap())),
        )
        .sign_with_keys(keys)
        .unwrap();
    let res = relay_client()
        .post(format!("{}/events", base(host)))
        .header("X-Pubkey", keys.public_key().to_hex())
        .header("Content-Type", "application/json")
        .body(serde_json::to_string(&event).unwrap())
        .send()
        .await
        .expect("relay unreachable");
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["accepted"], true, "kind {kind}: {body}");
}

/// The relay's answer to one huddle op: `Ok(body)` on 200, else the status.
async fn huddle(host: &str, keys: &Keys, channel: &str, op: Value) -> Result<Value, u16> {
    huddle_as(host, keys, None, channel, op).await
}

/// `owner` signs a NIP-OA auth tag making `keys` its agent.
async fn huddle_as(
    host: &str,
    keys: &Keys,
    owner: Option<&Keys>,
    channel: &str,
    op: Value,
) -> Result<Value, u16> {
    let url = format!("{}/huddle/{channel}", base(host));
    let body = serde_json::to_vec(&op).unwrap();
    let mut req = relay_client().post(&url);
    if let Some(owner) = owner {
        let tag = buzz_sdk::nip_oa::compute_auth_tag(owner, &keys.public_key(), "").unwrap();
        req = req.header("x-auth-tag", tag);
    }
    let res = req
        .header("Authorization", nip98_header(keys, "POST", &url, &body))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .expect("relay unreachable");
    let status = res.status().as_u16();
    if status == 200 {
        Ok(res.json().await.unwrap())
    } else {
        Err(status)
    }
}

async fn join(host: &str, keys: &Keys, channel: &str) -> Result<Value, u16> {
    let body = huddle(host, keys, channel, json!({"op": "join"})).await?;
    Ok(body["grant"].clone())
}

/// The minted token's claims, unverified: LiveKit is the verifier.
fn claims(grant: &Value) -> Value {
    let token = grant["token"].as_str().unwrap();
    let payload = token.split('.').nth(1).unwrap();
    use base64::Engine;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .unwrap();
    serde_json::from_slice(&raw).unwrap()
}

/// A member's grant admits at LiveKit, carries exactly the contract's room,
/// identity, lease and human sources; a non-member of the private channel is
/// refused before any token exists.
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay and the pinned livekit-server"]
async fn relay_mints_only_the_contract_grant_to_members() {
    let owner = Keys::generate();
    let ch = channel("127.0.0.1", &owner).await;
    let stranger = Keys::generate();
    assert_eq!(join("127.0.0.1", &stranger, &ch).await.err(), Some(403));

    let before = now();
    let grant = join("127.0.0.1", &owner, &ch).await.expect("member joins");
    validate(grant["token"].as_str().unwrap()).await.unwrap();
    let c = claims(&grant);
    let identity = format!(
        "{}:{}",
        owner.public_key().to_hex(),
        grant["admission"].as_str().unwrap()
    );
    assert_eq!(grant["identity"], identity.as_str());
    assert_eq!(c["sub"], identity.as_str());
    assert_eq!(c["video"]["room"], grant["room"]);
    let room = grant["room"].as_str().unwrap();
    assert!(
        room.ends_with(&format!(":{ch}")) && !room.contains(":agent:"),
        "{room}"
    );
    let deadline = grant["deadline"].as_i64().unwrap();
    assert!(
        deadline > before && deadline <= now() + 120,
        "deadline {deadline}"
    );
    assert_eq!(
        c["exp"].as_i64().unwrap(),
        deadline.min(c["nbf"].as_i64().unwrap() + 600)
    );
    assert_eq!(c["attributes"]["buzz.deadline"], deadline.to_string());
    assert_eq!(c["video"]["canPublishSources"], json!(["microphone"]));
    assert_eq!(c["video"]["canSubscribe"], true);
}

/// Community separation: the same channel id under another community's host
/// is refused, and the control mints in its own community's room only.
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay and the pinned livekit-server"]
async fn relay_refuses_a_channel_from_another_community() {
    let owner = Keys::generate();
    let ch = channel("127.0.0.1", &owner).await;
    let home = join("127.0.0.1", &owner, &ch)
        .await
        .expect("control: home community");
    assert_eq!(join("localhost", &owner, &ch).await.err(), Some(403));

    // The same person in their own channel in the other community gets a
    // room under that community, never the first one.
    let other = channel("localhost", &owner).await;
    let away = join("localhost", &owner, &other)
        .await
        .expect("other community");
    let community = |g: &Value| {
        g["room"]
            .as_str()
            .unwrap()
            .split(':')
            .nth(1)
            .unwrap()
            .to_owned()
    };
    assert_ne!(community(&home), community(&away));
}

/// G8: every main join is a new seat identity, so a revoked identity can never be
/// re-entered by rejoining.
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay and the pinned livekit-server"]
async fn rejoin_gets_a_new_identity() {
    let owner = Keys::generate();
    let ch = channel("127.0.0.1", &owner).await;
    let a = join("127.0.0.1", &owner, &ch).await.unwrap();
    let b = join("127.0.0.1", &owner, &ch).await.unwrap();
    assert_eq!(a["room"], b["room"], "control: same room");
    assert_ne!(a["identity"], b["identity"]);
    assert_ne!(a["admission"], b["admission"]);
}

/// Leave tombstones the exact admission even before it registers: its token
/// is refused afterwards, while a sibling admission's token still admits.
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay and the pinned livekit-server"]
async fn leave_revokes_exactly_that_admission() {
    let owner = Keys::generate();
    let ch = channel("127.0.0.1", &owner).await;
    let gone = join("127.0.0.1", &owner, &ch).await.unwrap();
    let kept = join("127.0.0.1", &owner, &ch).await.unwrap();
    let token = gone["token"].as_str().unwrap();
    validate(token).await.expect("control: admits before leave");

    let admission = gone["admission"].as_str().unwrap();
    // Someone else cannot leave on our behalf.
    let other = Keys::generate();
    huddle(
        "127.0.0.1",
        &other,
        &ch,
        json!({"op": "leave", "admission": admission}),
    )
    .await
    .unwrap();
    validate(token)
        .await
        .expect("another actor's leave touches nothing");

    huddle(
        "127.0.0.1",
        &owner,
        &ch,
        json!({"op": "leave", "admission": admission}),
    )
    .await
    .unwrap();
    assert!(revoked(validate(token).await), "left token still admits");
    validate(kept["token"].as_str().unwrap())
        .await
        .expect("sibling admission kept");
}

/// Renew needs a registered seat: a minted-but-absent admission cannot be
/// extended, and a malformed admission is refused, not parsed loosely.
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay and the pinned livekit-server"]
async fn renew_refuses_an_unregistered_or_malformed_admission() {
    let owner = Keys::generate();
    let ch = channel("127.0.0.1", &owner).await;
    let grant = join("127.0.0.1", &owner, &ch).await.unwrap();
    let admission = grant["admission"].as_str().unwrap();
    assert_eq!(
        huddle(
            "127.0.0.1",
            &owner,
            &ch,
            json!({"op": "renew", "admission": admission})
        )
        .await
        .err(),
        Some(403)
    );
    let upper = admission.to_uppercase();
    assert_eq!(
        huddle(
            "127.0.0.1",
            &owner,
            &ch,
            json!({"op": "renew", "admission": upper})
        )
        .await
        .err(),
        Some(403)
    );
}

// ── Relay-wired seat lifecycle ───────────────────────────────────────────────
//
// A registered seat, held over LiveKit's signal WebSocket alone, so the
// relay's sweep and renew act on a real participant. Run the relay
// with `BUZZ_LIVEKIT_LEASE_SECONDS=20 BUZZ_LIVEKIT_SWEEP_SECONDS=5`.

const LEASE: i64 = 20;
const TICK: i64 = 5;
/// LiveKit's join timeout for a participant that never goes ACTIVE.
const SEAT_LIFE: i64 = 60;

/// A seat held by a signal-only client: the `/rtc` WebSocket, JoinResponse,
/// pings, and nothing else (no SDP, no ICE). `pinging: false` is the control
/// that LiveKit drops a client that goes silent.
struct Seat {
    joined: i64,
    task: tokio::task::JoinHandle<Option<i64>>,
}

impl Seat {
    async fn hold(token: &str, secs: u64) -> Self {
        Self::connect(token, secs, true).await
    }

    async fn connect(token: &str, secs: u64, pinging: bool) -> Self {
        Self::open(token, secs, pinging)
            .await
            .expect("signal connect refused")
    }

    /// [`Seat::connect`], or `None` when LiveKit refuses the token at its
    /// revocation check (HTTP 401 on the upgrade).
    async fn open(token: &str, secs: u64, pinging: bool) -> Option<Self> {
        use futures_util::{SinkExt, StreamExt};
        use livekit_protocol::{
            signal_request, signal_response, Ping, SignalRequest, SignalResponse,
        };
        use prost::Message as _;
        use tokio_tungstenite::tungstenite::Message;
        let url = format!(
            "{}/rtc?access_token={token}",
            lk_url().replacen("http", "ws", 1)
        );
        let mut ws = match tokio_tungstenite::connect_async(url).await {
            Ok((ws, _)) => ws,
            Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status() == 401 => {
                return None
            }
            Err(e) => panic!("signal connect: {e}"),
        };
        let interval = loop {
            let Some(Ok(Message::Binary(bytes))) = ws.next().await else {
                panic!("seat did not join");
            };
            if let Some(signal_response::Message::Join(join)) =
                SignalResponse::decode(bytes).unwrap().message
            {
                break join.ping_interval.max(1) as u64;
            }
        };
        let task = tokio::spawn(async move {
            let until = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
            let mut ping = tokio::time::interval(std::time::Duration::from_secs(interval));
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(until) => {
                        let _ = ws.close(None).await;
                        return None;
                    }
                    _ = ping.tick(), if pinging => {
                        let req = SignalRequest {
                            message: Some(signal_request::Message::PingReq(Ping {
                                timestamp: now() * 1000,
                                rtt: 0,
                            })),
                        };
                        if ws.send(Message::Binary(req.encode_to_vec().into())).await.is_err() {
                            return Some(now());
                        }
                    }
                    frame = ws.next() => match frame {
                        Some(Ok(Message::Binary(bytes))) => {
                            if let Ok(SignalResponse {
                                message: Some(signal_response::Message::Leave(_)),
                            }) = SignalResponse::decode(bytes)
                            {
                                return Some(now());
                            }
                        }
                        Some(Ok(_)) => {}
                        _ => return Some(now()),
                    },
                }
            }
        });
        Some(Self {
            joined: now(),
            task,
        })
    }

    /// Drop the socket without `leave`, as a crashed client would.
    fn drop_connection(self) {
        self.task.abort();
    }

    /// Fail a gate whose decisive moment is not safely before LiveKit's own
    /// removal of a signal-only seat joined at `joined`.
    fn window(joined: i64, by: i64) {
        assert!(
            by < joined + SEAT_LIFE - 10,
            "gate window +{} s reaches the seat's join timeout",
            by - joined
        );
    }

    /// Unix second LiveKit dropped the seat, or `None` if the hold ran out.
    /// `by` is the latest second the gate allows, checked against the window.
    async fn gone(self, by: i64) -> Option<i64> {
        Self::window(self.joined, by);
        self.task.await.unwrap()
    }
}

/// A participant as LiveKit lists it, or `None` if absent.
async fn participant(room: &str, identity: &str) -> Option<Value> {
    let admin = token(
        json!({"roomAdmin": true, "room": room}),
        "buzz-e2e",
        now() - 5,
    );
    let res: Value = reqwest::Client::new()
        .post(format!(
            "{}/twirp/livekit.RoomService/ListParticipants",
            lk_url()
        ))
        .bearer_auth(admin)
        .json(&json!({"room": room}))
        .send()
        .await
        .expect("livekit-server unreachable")
        .json()
        .await
        .unwrap();
    res["participants"]
        .as_array()?
        .iter()
        .find(|p| p["identity"] == identity)
        .cloned()
}

/// The seat's effective deadline: a side seat also carries its agent's lease.
fn seat_deadline(p: &Value) -> i64 {
    ["buzz.deadline", "buzz.agent.deadline"]
        .iter()
        .filter_map(|key| p["attributes"][key].as_str())
        .map(|raw| raw.parse::<i64>().unwrap())
        .min()
        .unwrap()
}

async fn grant_and_seat(owner: &Keys) -> (String, Value, Seat) {
    let ch = channel("127.0.0.1", owner).await;
    let grant = join("127.0.0.1", owner, &ch).await.unwrap();
    let seat = Seat::hold(grant["token"].as_str().unwrap(), 120).await;
    (ch, grant, seat)
}

/// Without renewal the sweep removes the seat after its deadline, within one
/// tick, and not before (the control: present until the deadline).
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay, the pinned livekit-server"]
async fn unrenewed_seat_is_swept_after_its_deadline() {
    let owner = Keys::generate();
    let (_, grant, seat) = grant_and_seat(&owner).await;
    let deadline = grant["deadline"].as_i64().unwrap();
    let p = participant(
        grant["room"].as_str().unwrap(),
        grant["identity"].as_str().unwrap(),
    )
    .await
    .expect("control: seat registered");
    assert_eq!(seat_deadline(&p), deadline);
    let gone = seat
        .gone(deadline + TICK + 1)
        .await
        .expect("seat was never removed");
    assert!(
        gone >= deadline,
        "removed at {gone}, before deadline {deadline}"
    );
    assert!(
        gone <= deadline + TICK + 1,
        "removed at {gone}, deadline {deadline} + tick {TICK}"
    );
}

/// Renewal extends `buzz.deadline` in place (same sid, no reconnect), and the
/// renewed seat outlives its first deadline by more than a tick.
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay, the pinned livekit-server"]
async fn renew_extends_the_seat_in_place() {
    let owner = Keys::generate();
    let (ch, grant, seat) = grant_and_seat(&owner).await;
    let (room, identity) = (
        grant["room"].as_str().unwrap(),
        grant["identity"].as_str().unwrap(),
    );
    let first = participant(room, identity)
        .await
        .expect("control: registered");
    let d0 = seat_deadline(&first);
    tokio::time::sleep(std::time::Duration::from_secs((LEASE / 2) as u64)).await;
    let renew = json!({"op": "renew", "admission": grant["admission"]});
    let decided = now();
    let renewed = huddle("127.0.0.1", &owner, &ch, renew)
        .await
        .expect("renew");
    let d1 = renewed["deadline"].as_i64().unwrap();
    assert!(
        d1 > d0 && (decided..=now()).contains(&(d1 - LEASE)),
        "d0 {d0} d1 {d1}"
    );
    let after = participant(room, identity).await.expect("still seated");
    assert_eq!(seat_deadline(&after), d1);
    assert_eq!(after["sid"], first["sid"], "renew must not reconnect");
    tokio::time::sleep(std::time::Duration::from_secs(
        (d0 + TICK + 2 - now()).max(0) as u64,
    ))
    .await;
    assert!(
        participant(room, identity).await.is_some(),
        "renewed seat swept at the old deadline"
    );
    let gone = seat
        .gone(d1 + TICK + 1)
        .await
        .expect("renewed seat never removed");
    assert!((d1..=d1 + TICK + 1).contains(&gone), "gone {gone}, d1 {d1}");
}

/// Hold the relay's next `ListParticipants` for `room` at lkproxy for `secs`:
/// a renew's listing precedes its decision.
fn hold(room: &str, secs: u64) {
    let f = std::env::var("LKPROXY_FAIL").unwrap();
    let _ = std::fs::remove_file(format!("{f}.held"));
    let _ = std::fs::remove_file(format!("{f}.hold.hit"));
    std::fs::write(format!("{f}.tmp"), format!("{room} {secs}")).unwrap();
    std::fs::rename(format!("{f}.tmp"), format!("{f}.hold")).unwrap();
}

/// Whether the proxy served the hold in full, clearing an unclaimed one.
fn release() -> bool {
    let f = std::env::var("LKPROXY_FAIL").unwrap();
    let _ = std::fs::remove_file(format!("{f}.hold"));
    let _ = std::fs::remove_file(format!("{f}.held"));
    std::fs::remove_file(format!("{f}.hold.hit")).is_ok()
}

/// Gate 8, delayed renewal. A renew held past the seat's deadline is refused
/// (`old_deadline <= now`) and the seat goes at that deadline, not before and
/// within a tick; a renew held while the owner removes the member keeps the
/// seat no longer than a tick. Controls: `HOLD = 0` applies the renew in time,
/// and the first arm fails on "seat outlived its deadline"; without the 9001
/// the held renew succeeds, and the second fails on "renew applied across the
/// revoke".
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay behind lkproxy, the pinned livekit-server"]
async fn a_renew_held_past_its_deadline_or_a_revoke_keeps_no_seat() {
    const HOLD: u64 = 3;
    let owner = Keys::generate();
    let (ch, grant, seat) = grant_and_seat(&owner).await;
    let (room, identity) = (
        grant["room"].as_str().unwrap(),
        grant["identity"].as_str().unwrap(),
    );
    let old = seat_deadline(&participant(room, identity).await.expect("registered"));
    tokio::time::sleep(std::time::Duration::from_secs((old - 2 - now()) as u64)).await;
    hold(room, HOLD);
    let renew = json!({"op": "renew", "admission": grant["admission"]});
    let renewed = huddle("127.0.0.1", &owner, &ch, renew).await;
    assert!(release(), "the relay never listed the held room");
    let gone = seat.gone(old + TICK + 1).await.expect("seat never removed");
    assert!(
        gone >= old,
        "seat removed {} s before its deadline",
        old - gone
    );
    assert!(
        gone <= old + TICK + 1,
        "seat outlived its deadline by {} s",
        gone - old
    );
    assert_eq!(renewed.err(), Some(403), "renew decided past its deadline");

    let member = Keys::generate();
    moderate(&owner, 9000, &ch, &member).await;
    let grant = join("127.0.0.1", &member, &ch).await.expect("member joins");
    let seat = Seat::hold(grant["token"].as_str().unwrap(), 120).await;
    hold(room, 4);
    let renew = json!({"op": "renew", "admission": grant["admission"]});
    let revoke = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        moderate(&owner, 9001, &ch, &member).await;
        now()
    };
    let (renewed, revoked) = tokio::join!(huddle("127.0.0.1", &member, &ch, renew), revoke);
    assert!(release(), "the relay never listed the held room");
    assert_eq!(renewed.err(), Some(403), "renew applied across the revoke");
    let gone = seat
        .gone(revoked + TICK + 1)
        .await
        .expect("revoked seat kept");
    assert!(
        gone <= revoked + TICK + 1 && gone < grant["deadline"].as_i64().unwrap(),
        "revoked at {revoked}, gone {gone}, deadline {}",
        grant["deadline"]
    );
}

/// Leave removes a live, registered seat at once, not at its deadline.
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay, the pinned livekit-server"]
async fn leave_removes_a_live_seat() {
    let owner = Keys::generate();
    let (ch, grant, seat) = grant_and_seat(&owner).await;
    let leave = json!({"op": "leave", "admission": grant["admission"]});
    let left = now();
    huddle("127.0.0.1", &owner, &ch, leave).await.unwrap();
    let gone = seat
        .gone(left + 2)
        .await
        .expect("seat not removed by leave");
    assert!(gone <= left + 2, "left {left}, gone {gone}");
    assert!(gone < grant["deadline"].as_i64().unwrap());
}

/// Gate 9, absent main. The owner's and agent's main connections drop
/// without `leave` (leave removes side identities itself and would bypass the
/// sweep), the main room closes on its departure timeout (1 s, set at
/// creation), and the side seat, still connected, must be gone within one tick
/// of the room closing and before its own `buzz.deadline`, so expiry cannot be
/// what removed it.
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay and the pinned livekit-server"]
async fn side_seat_dies_with_its_main_room() {
    let (side, seat, main, (m, a)) = owner_agent_side_seat().await;
    let deadline = side["deadline"].as_i64().unwrap();
    m.drop_connection();
    a.drop_connection();
    let finished = loop {
        if !rooms().await.contains(&main) {
            break now();
        }
        assert!(now() < deadline, "main room never closed");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    assert!(
        finished + TICK + 1 < deadline,
        "test too slow: room closed at {finished}, deadline {deadline}"
    );
    let gone = seat
        .gone(finished + TICK + 1)
        .await
        .expect("side seat outlived its main room");
    assert!(
        gone <= finished + TICK + 1 && gone < deadline,
        "room closed {finished}, side gone {gone}, deadline {deadline}"
    );
    eprintln!(
        "side gone {} s after the room closed, {} s before its deadline",
        gone - finished,
        deadline - gone
    );
}

async fn rooms() -> Vec<String> {
    let admin = token(json!({"roomList": true}), "buzz-e2e", now() - 5);
    let res: Value = reqwest::Client::new()
        .post(format!("{}/twirp/livekit.RoomService/ListRooms", lk_url()))
        .bearer_auth(admin)
        .json(&json!({}))
        .send()
        .await
        .expect("livekit-server unreachable")
        .json()
        .await
        .unwrap();
    res["rooms"]
        .as_array()
        .map(|r| {
            r.iter()
                .map(|r| r["name"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Gate 9, unreadable main: while the main room's listing fails, the side
/// seat is kept for retry, not evicted. The relay's RoomService URL must be
/// `LKPROXY_URL` (`.scratch/lkproxy.py`), which answers 503 for the room
/// named in `LKPROXY_FAIL`.
#[tokio::test]
#[ignore = "requires a LiveKit-wired relay behind lkproxy, the pinned livekit-server"]
async fn side_seat_survives_an_unreadable_main_room() {
    let fail = std::env::var("LKPROXY_FAIL").expect("LKPROXY_FAIL: the proxy's fail file");
    let (side, seat, main, _mains) = owner_agent_side_seat().await;
    let (room, identity) = (
        side["room"].as_str().unwrap(),
        side["identity"].as_str().unwrap(),
    );
    let hit = format!("{fail}.hit");
    let _ = std::fs::remove_file(&hit);
    std::fs::write(&fail, &main).unwrap();
    // The control the proxy works: the relay's own path to the room fails.
    let proxied = reqwest::Client::new()
        .post(format!(
            "{}/twirp/livekit.RoomService/ListParticipants",
            std::env::var("LKPROXY_URL").unwrap()
        ))
        .json(&json!({"room": main}))
        .send()
        .await
        .unwrap();
    assert_eq!(proxied.status().as_u16(), 503);
    tokio::time::sleep(std::time::Duration::from_secs((2 * TICK + 1) as u64)).await;
    Seat::window(seat.joined, now());
    let still = participant(room, identity).await;
    std::fs::remove_file(&fail).unwrap();
    assert!(
        std::path::Path::new(&hit).exists(),
        "relay never listed the unreadable main"
    );
    assert!(
        now() < side["deadline"].as_i64().unwrap(),
        "test too slow: deadline passed"
    );
    assert!(
        still.is_some(),
        "side seat evicted while its main was unreadable"
    );
    drop((seat, _mains));
}

/// An owner and its agent seated in a fresh open channel's main room, and the
/// owner's side seat with that agent: (side grant, side seat, main room,
/// main seats to keep alive).
async fn owner_agent_side_seat() -> (Value, Seat, String, (Seat, Seat)) {
    let h = owner_agent_side().await;
    (h.side, h.seat, h.main, h.mains)
}

/// [`owner_agent_side_seat`] with the parties, so a gate can renew as either.
struct SideHuddle {
    owner: Keys,
    agent: Keys,
    ch: String,
    mine: Value,
    theirs: Value,
    side: Value,
    seat: Seat,
    main: String,
    mains: (Seat, Seat),
}

async fn owner_agent_side() -> SideHuddle {
    let (owner, agent) = (Keys::generate(), Keys::generate());
    let ch = channel_with("127.0.0.1", &owner, "open").await;
    let mine = join("127.0.0.1", &owner, &ch).await.unwrap();
    let theirs = huddle_as(
        "127.0.0.1",
        &agent,
        Some(&owner),
        &ch,
        json!({"op": "join"}),
    )
    .await
    .expect("agent joins under its owner")["grant"]
        .clone();
    // Pre-create the main room so it closes 1 s after its last departure.
    let admin = token(json!({"roomCreate": true}), "buzz-e2e", now() - 5);
    let created = reqwest::Client::new()
        .post(format!("{}/twirp/livekit.RoomService/CreateRoom", lk_url()))
        .bearer_auth(admin)
        .json(&json!({"name": mine["room"], "departureTimeout": 1, "emptyTimeout": 1}))
        .send()
        .await
        .unwrap();
    assert!(created.status().is_success(), "create main room");
    let _m = Seat::hold(mine["token"].as_str().unwrap(), 120).await;
    let _a = Seat::hold(theirs["token"].as_str().unwrap(), 120).await;
    let sides = huddle(
        "127.0.0.1",
        &owner,
        &ch,
        json!({"op": "side_rooms", "admission": mine["admission"]}),
    )
    .await
    .expect("owner gets the side room")["grants"]
        .clone();
    let side = &sides.as_array().expect("grants")[0];
    assert!(side["room"]
        .as_str()
        .unwrap()
        .ends_with(theirs["identity"].as_str().unwrap()));
    let seat = Seat::hold(side["token"].as_str().unwrap(), 120).await;
    assert!(
        participant(
            side["room"].as_str().unwrap(),
            side["identity"].as_str().unwrap()
        )
        .await
        .is_some(),
        "control: side seat registered"
    );

    SideHuddle {
        main: mine["room"].as_str().unwrap().to_owned(),
        side: side.clone(),
        seat,
        mains: (_m, _a),
        owner,
        agent,
        ch,
        mine,
        theirs,
    }
}

/// The seat rig's own control. LiveKit removes a participant that never goes
/// ACTIVE (ICE) one minute after joining, pinging or not (room.go:502-506,
/// `Verify`), so a signal-only seat lives exactly [join, join + 60 s). Every
/// relay gate here ends well inside that window (lease 20 s), and this test
/// proves both sides: still listed past lease + tick, gone by LiveKit itself at
/// about 60 s. A gate whose bound reached 60 s could pass on that timeout, so
/// [`Seat::window`] refuses one.
#[tokio::test]
#[ignore = "requires the pinned livekit-server"]
async fn signal_only_seat_lives_for_livekits_join_timeout() {
    let r = room("seat");
    let (pinging, silent) = ("pk:pinging", "pk:silent");
    let a = Seat::hold(&join_token(&r, pinging, now()), 120).await;
    let b = Seat::connect(&join_token(&r, silent, now()), 120, false).await;
    let joined = now();
    tokio::time::sleep(std::time::Duration::from_secs((LEASE + TICK + 2) as u64)).await;
    assert!(
        participant(&r, pinging).await.is_some(),
        "seat lost before lease + tick"
    );
    assert!(
        participant(&r, silent).await.is_some(),
        "silent seat lost before lease + tick"
    );
    for seat in [a, b] {
        let gone = seat
            .task
            .await
            .unwrap()
            .expect("LiveKit never dropped a signal-only seat");
        assert!(
            (joined + SEAT_LIFE - 5..=joined + SEAT_LIFE + 5).contains(&gone),
            "dropped at +{}",
            gone - joined
        );
    }
}

/// What LiveKit answers to an `AddTrack` for each source, signal-only: `Some(true)`
/// is `TrackPublishedResponse`, `Some(false)` is `RequestResponse{NOT_ALLOWED}`
/// (participant.go `AddTrack` checks `CanPublishSource` first), `None` is
/// silence. No media flows; the server judges the request against the token.
async fn publish(token: &str, sources: &[livekit_protocol::TrackSource]) -> Vec<Option<bool>> {
    use futures_util::{SinkExt, StreamExt};
    use livekit_protocol::{
        request_response, signal_request, signal_response, AddTrackRequest, SignalRequest,
        SignalResponse, TrackType,
    };
    use prost::Message as _;
    use tokio_tungstenite::tungstenite::Message;
    let url = format!(
        "{}/rtc?access_token={token}",
        lk_url().replacen("http", "ws", 1)
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("signal connect");
    loop {
        let Some(Ok(Message::Binary(bytes))) = ws.next().await else {
            panic!("publisher did not join");
        };
        if let Some(signal_response::Message::Join(_)) =
            SignalResponse::decode(bytes).unwrap().message
        {
            break;
        }
    }
    for (i, source) in sources.iter().enumerate() {
        let audio = matches!(
            source,
            livekit_protocol::TrackSource::Microphone
                | livekit_protocol::TrackSource::ScreenShareAudio
        );
        let req = SignalRequest {
            message: Some(signal_request::Message::AddTrack(AddTrackRequest {
                cid: format!("t{i}"),
                name: format!("t{i}"),
                r#type: if audio {
                    TrackType::Audio
                } else {
                    TrackType::Video
                } as i32,
                source: *source as i32,
                width: if audio { 0 } else { 640 },
                height: if audio { 0 } else { 480 },
                ..Default::default()
            })),
        };
        ws.send(Message::Binary(req.encode_to_vec().into()))
            .await
            .unwrap();
    }
    let mut out = vec![None; sources.len()];
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    let slot = |cid: &str| cid.strip_prefix('t').and_then(|n| n.parse::<usize>().ok());
    while let Ok(Some(Ok(frame))) = tokio::time::timeout_at(until, ws.next()).await {
        let Message::Binary(bytes) = frame else {
            continue;
        };
        match SignalResponse::decode(bytes).unwrap().message {
            Some(signal_response::Message::TrackPublished(t)) => {
                if let Some(i) = slot(&t.cid) {
                    out[i] = Some(true);
                }
            }
            Some(signal_response::Message::RequestResponse(r))
                if r.reason == request_response::Reason::NotAllowed as i32 =>
            {
                if let Some(request_response::Request::AddTrack(t)) = r.request {
                    if let Some(i) = slot(&t.cid) {
                        out[i] = Some(false);
                    }
                }
            }
            _ => {}
        }
    }
    let _ = ws.close(None).await;
    out
}

/// E6b: in a side room only the agent's owner publishes, and only a microphone;
/// the agent itself publishes nothing; another human gets no side grant at all.
/// LiveKit judges every minted token. Controls in the same run: the owner's
/// microphone and the agent's main-room microphone must be *published*, so a
/// refusal is never the probe failing to see an answer.
#[tokio::test]
#[ignore = "requires the pinned livekit-server and a LiveKit-enabled relay"]
async fn only_the_owner_publishes_in_a_side_room_and_only_a_microphone() {
    use livekit_protocol::TrackSource::{Camera, Microphone, ScreenShare};
    let (owner, agent, other) = (Keys::generate(), Keys::generate(), Keys::generate());
    let ch = channel_with("127.0.0.1", &owner, "open").await;
    let mine = join("127.0.0.1", &owner, &ch).await.unwrap();
    let theirs = huddle_as(
        "127.0.0.1",
        &agent,
        Some(&owner),
        &ch,
        json!({"op": "join"}),
    )
    .await
    .expect("agent joins under its owner")["grant"]
        .clone();
    let stranger = join("127.0.0.1", &other, &ch)
        .await
        .expect("other human joins");
    // Control: the agent publishes its microphone in the main room.
    assert_eq!(
        publish(theirs["token"].as_str().unwrap(), &[Microphone]).await,
        [Some(true)],
        "control: agent microphone in the main room"
    );
    let _seats = (
        Seat::hold(mine["token"].as_str().unwrap(), 50).await,
        Seat::hold(theirs["token"].as_str().unwrap(), 50).await,
        Seat::hold(stranger["token"].as_str().unwrap(), 50).await,
    );
    let side_of = |grants: Value| {
        grants["grants"]
            .as_array()
            .expect("grants")
            .iter()
            .find(|g| {
                g["room"]
                    .as_str()
                    .unwrap()
                    .ends_with(theirs["identity"].as_str().unwrap())
            })
            .cloned()
    };
    let op = |admission: &Value| json!({"op": "side_rooms", "admission": admission});
    let owners = side_of(
        huddle("127.0.0.1", &owner, &ch, op(&mine["admission"]))
            .await
            .unwrap(),
    )
    .expect("owner gets the side room");
    let agents = side_of(
        huddle_as(
            "127.0.0.1",
            &agent,
            Some(&owner),
            &ch,
            op(&theirs["admission"]),
        )
        .await
        .unwrap(),
    )
    .expect("agent gets its side room");
    assert_eq!(owners["room"], agents["room"]);
    match huddle("127.0.0.1", &other, &ch, op(&stranger["admission"])).await {
        Ok(body) => assert!(side_of(body).is_none(), "another human got a side grant"),
        Err(code) => assert_eq!(code, 403),
    }
    assert_eq!(
        publish(
            owners["token"].as_str().unwrap(),
            &[Microphone, Camera, ScreenShare]
        )
        .await,
        [Some(true), Some(false), Some(false)],
        "owner in the side room: microphone only"
    );
    assert_eq!(
        publish(agents["token"].as_str().unwrap(), &[Microphone, Camera]).await,
        [Some(false), Some(false)],
        "agent in its side room publishes nothing"
    );
}

/// `UpdateParticipant` the live seat's whole permission (LiveKit replaces it).
async fn set_permission(room: &str, identity: &str, permission: Value) {
    let admin = token(
        json!({"roomAdmin": true, "room": room}),
        "buzz-e2e",
        now() - 5,
    );
    let res = reqwest::Client::new()
        .post(format!(
            "{}/twirp/livekit.RoomService/UpdateParticipant",
            lk_url()
        ))
        .bearer_auth(admin)
        .json(&json!({"room": room, "identity": identity, "permission": permission}))
        .send()
        .await
        .unwrap();
    assert!(
        res.status().is_success(),
        "UpdateParticipant {}",
        res.status()
    );
}

/// The pinned SFU applies timeout permissions in place and revokes an older
/// publishing credential when UpdateParticipant changes permissions.
#[tokio::test]
#[ignore = "requires pinned livekit-server with token_revocation.enabled"]
async fn timeout_permissions_change_in_place_and_revoke_older_token() {
    let room = room("timeout-permission");
    let identity = "pk:timeout";
    let publishing = json!({
        "roomJoin": true, "room": room, "canPublish": true,
        "canPublishSources": ["microphone"], "canSubscribe": true,
        "canPublishData": false, "canUpdateOwnMetadata": false,
    });
    let current = token(publishing.clone(), identity, now() - 1);
    let aged = token(publishing, identity, now() - 90);
    validate(&aged)
        .await
        .expect("aged token valid before update");
    let seat = Seat::hold(&current, 30).await;
    let initial = participant(&room, identity)
        .await
        .expect("publisher present");
    let sid = initial["sid"].as_str().expect("publisher SID");
    assert_eq!(initial["permission"]["can_publish"], true);
    assert_eq!(initial["permission"]["can_subscribe"], true);

    set_permission(&room, identity, json!({"canSubscribe": true})).await;
    let demoted = participant(&room, identity)
        .await
        .expect("listener present");
    assert_eq!(demoted["sid"], sid);
    assert_eq!(demoted["permission"]["can_publish"], false);
    assert_eq!(demoted["permission"]["can_subscribe"], true);
    assert!(
        revoked(validate(&aged).await),
        "older publishing token survived"
    );

    set_permission(
        &room,
        identity,
        json!({
            "canPublish": true, "canPublishSources": ["MICROPHONE"], "canSubscribe": true,
        }),
    )
    .await;
    let restored = participant(&room, identity)
        .await
        .expect("publisher still present");
    assert_eq!(restored["sid"], sid);
    assert_eq!(restored["permission"]["can_publish"], true);
    assert_eq!(
        restored["permission"]["can_publish_sources"],
        json!(["MICROPHONE"])
    );
    assert_eq!(restored["permission"]["can_subscribe"], true);
    seat.drop_connection();
}

/// A live side seat whose wire permission drifts wider than its grant is
/// removed within one tick and before its own `buzz.deadline`. Control in the
/// same run: rewriting the exact granted permission (mic only, no subscribe)
/// keeps the seat past a tick, so the write itself never evicts.
#[tokio::test]
#[ignore = "requires the pinned livekit-server and a LiveKit-enabled relay"]
async fn side_seat_widened_on_the_wire_is_removed() {
    let granted = json!({"canPublish": true, "canPublishSources": [2], "canSubscribe": false});
    let widened = [
        (
            "canSubscribe",
            json!({"canPublish": true, "canPublishSources": [2], "canSubscribe": true}),
        ),
        (
            "canPublishData",
            json!({"canPublish": true, "canPublishSources": [2], "canPublishData": true}),
        ),
        (
            "camera",
            json!({"canPublish": true, "canPublishSources": [2, 1]}),
        ),
    ];
    for (what, permission) in widened {
        let (side, seat, _main, _mains) = owner_agent_side_seat().await;
        let (room, id) = (
            side["room"].as_str().unwrap(),
            side["identity"].as_str().unwrap(),
        );
        let deadline = seat_deadline(&participant(room, id).await.unwrap());
        set_permission(room, id, granted.clone()).await;
        tokio::time::sleep(std::time::Duration::from_secs((TICK + 1) as u64)).await;
        assert!(
            participant(room, id).await.is_some(),
            "control: rewriting the granted permission evicted the seat"
        );
        let widened_at = now();
        assert!(widened_at + TICK + 1 < deadline, "test too slow for {what}");
        set_permission(room, id, permission).await;
        let gone = seat.gone(widened_at + TICK + 1).await.expect("seat kept");
        assert!(
            gone <= widened_at + TICK + 1 && gone < deadline,
            "{what}: widened at {widened_at}, gone {gone}, deadline {deadline}"
        );
        eprintln!(
            "{what}: gone {} s after widening, {} s before its deadline",
            gone - widened_at,
            deadline - gone
        );
    }
}

/// S1, side recovery (docs/livekit-huddles.md, Revocation, G8): a side grant
/// reuses its holder's main admission, so a side removal's 30 s cutoff also
/// refuses the relay's next side grant on that admission. The relay still
/// answers 200; LiveKit is what refuses it. A fresh main join is the
/// recovery: its new identity gets a side grant LiveKit admits.
#[tokio::test]
#[ignore = "requires the pinned livekit-server and a LiveKit-enabled relay"]
async fn a_refused_side_grant_recovers_by_rejoining_main() {
    let h = owner_agent_side().await;
    let (room, id) = (
        h.side["room"].as_str().unwrap(),
        h.side["identity"].as_str().unwrap(),
    );
    // The sweep removes a widened side seat, with its 30 s cutoff.
    let widened_at = now();
    set_permission(
        room,
        id,
        json!({"canPublish": true, "canPublishSources": [2], "canSubscribe": true}),
    )
    .await;
    h.seat
        .gone(widened_at + TICK + 1)
        .await
        .expect("control: the sweep removed the widened side seat");
    let side_grant = |keys: Keys, admission: Value| {
        let ch = h.ch.clone();
        async move {
            huddle(
                "127.0.0.1",
                &keys,
                &ch,
                json!({"op": "side_rooms", "admission": admission}),
            )
            .await
            .expect("relay mints the side grant")["grants"][0]
                .clone()
        }
    };

    // 1. Same main admission: the relay mints, LiveKit refuses.
    let refused = side_grant(h.owner.clone(), h.mine["admission"].clone()).await;
    assert_eq!(
        refused["identity"], h.side["identity"],
        "reuses the main identity"
    );
    assert!(
        refused["deadline"].as_i64().unwrap() > now(),
        "control: an unexpired grant"
    );
    assert!(
        revoked(validate(refused["token"].as_str().unwrap()).await),
        "LiveKit admitted a side grant inside its own removal's cutoff"
    );
    assert!(
        Seat::open(refused["token"].as_str().unwrap(), 5, true)
            .await
            .is_none(),
        "LiveKit seated a side grant inside its own removal's cutoff"
    );

    // 2. Rejoin main: a new admission, so a new identity.
    let fresh = join("127.0.0.1", &h.owner, &h.ch).await.unwrap();
    assert_ne!(fresh["identity"], h.mine["identity"]);
    let _main = Seat::hold(fresh["token"].as_str().unwrap(), 40).await;

    // 3. A side grant tied to the new admission, and LiveKit seats it.
    let recovered = side_grant(h.owner.clone(), fresh["admission"].clone()).await;
    let seat = Seat::open(recovered["token"].as_str().unwrap(), 20, true)
        .await
        .expect("LiveKit refused the side grant after a fresh main admission");
    assert_eq!(recovered["room"], h.side["room"], "same side room");
    assert_eq!(recovered["identity"], fresh["identity"]);
    assert!(
        participant(room, recovered["identity"].as_str().unwrap())
            .await
            .is_some(),
        "recovered side seat not registered"
    );
    eprintln!("recovered {} s after the removal", now() - widened_at);
    seat.drop_connection();
}

/// Gate 4: owner and agent renew at staggered times; every renewal by either
/// side extends the owner's side seat in place to exactly min(owner, agent)
/// main deadlines. When the owner stops renewing, the side seat is gone by
/// that min + one tick, and not before it.
#[tokio::test]
#[ignore = "requires the pinned livekit-server and a LiveKit-enabled relay"]
async fn staggered_renewal_carries_the_side_seat_on_the_earlier_deadline() {
    let h = owner_agent_side().await;
    let (room, id) = (
        h.side["room"].as_str().unwrap(),
        h.side["identity"].as_str().unwrap(),
    );
    let sid = participant(room, id).await.unwrap()["sid"].clone();
    let mut owner_d = h.mine["deadline"].as_i64().unwrap();
    let mut agent_d = h.theirs["deadline"].as_i64().unwrap();
    let ch = h.ch.clone();
    let renew = |who: &'static str| {
        let (keys, owner, admission) = if who == "owner" {
            (h.owner.clone(), None, h.mine["admission"].clone())
        } else {
            (
                h.agent.clone(),
                Some(h.owner.clone()),
                h.theirs["admission"].clone(),
            )
        };
        let ch = ch.clone();
        async move {
            huddle_as(
                "127.0.0.1",
                &keys,
                owner.as_ref(),
                &ch,
                json!({"op": "renew", "admission": admission}),
            )
            .await
            .unwrap_or_else(|c| panic!("{who} renew: {c}"))["deadline"]
                .as_i64()
                .unwrap()
        }
    };
    let pause = |s: u64| tokio::time::sleep(std::time::Duration::from_secs(s));
    // agent, then owner, then agent: the owner's renew and the agent's renew
    // must each move the side seat, since each one raises the earlier side.
    let mut side_d = seat_deadline(&participant(room, id).await.unwrap());
    for (n, who) in ["agent", "owner", "agent"].into_iter().enumerate() {
        pause(4).await;
        let d = renew(who).await;
        if who == "owner" {
            owner_d = d
        } else {
            agent_d = d
        }
        let p = participant(room, id)
            .await
            .expect("side seat lost while both renew");
        assert_eq!(
            seat_deadline(&p),
            owner_d.min(agent_d),
            "after {who} renew: side deadline is not min(owner {owner_d}, agent {agent_d})"
        );
        assert_eq!(p["sid"], sid, "renewal reconnected the side seat");
        if n > 0 {
            assert!(
                seat_deadline(&p) > side_d,
                "{who} renew did not extend the side seat"
            );
        }
        side_d = seat_deadline(&p);
    }
    // The owner stopped renewing after its renew; the agent's later renew
    // pushed agent_d past it, so the side seat now rides on owner_d alone.
    let bound = owner_d.min(agent_d);
    assert!(agent_d > owner_d && bound > h.side["deadline"].as_i64().unwrap());
    let gone = h.seat.gone(bound + TICK + 1).await.expect("side seat kept");
    assert!(
        (bound..=bound + TICK + 1).contains(&gone),
        "side seat gone at {gone}, owner deadline {owner_d}, agent {agent_d}"
    );
    eprintln!(
        "side seat gone {} s after the owner's deadline",
        gone - bound
    );
    drop(h.mains);
}

/// Leave race. `leave` tombstones the admission with a cutoff 30 s ahead, so
/// a token presented after it is refused; but a join already past LiveKit's
/// revocation check (rtcservice.go:387) registers (:410) whenever it gets
/// there, and if that is after the leave's RemoveParticipant nothing removes
/// it but its deadline. Race many joins against their leave: each seat is
/// refused, removed by the leave, or registers past it and is then gone
/// within one tick after its deadline and not before. Nothing else.
#[tokio::test]
#[ignore = "requires the pinned livekit-server and a LiveKit-enabled relay"]
async fn a_join_in_flight_across_leave_lives_until_its_deadline() {
    const TRIALS: i64 = 40;
    let trials = (0..TRIALS).map(|i| async move {
        let owner = Keys::generate();
        let ch = channel_with("127.0.0.1", &owner, "open").await;
        let grant = join("127.0.0.1", &owner, &ch).await.unwrap();
        let token = grant["token"].as_str().unwrap().to_owned();
        let leave = json!({"op": "leave", "admission": grant["admission"]});
        // Spread the joins ±250 ms around the leave, wider than a leave POST
        // takes under full-file load, so some joins land after the tombstone.
        let skew = std::time::Duration::from_millis((i * 500 / TRIALS) as u64);
        let seat = async {
            tokio::time::sleep(skew).await;
            Seat::open(&token, 120, true).await
        };
        let left = async {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let t = now();
            huddle("127.0.0.1", &owner, &ch, leave).await.unwrap();
            t
        };
        let (seat, left) = tokio::join!(seat, left);
        (grant["deadline"].as_i64().unwrap(), left, seat)
    });
    let results = futures_util::future::join_all(trials).await;
    let (mut refused, mut by_leave, mut in_flight) = (0, 0, 0);
    for (deadline, left, seat) in results {
        let Some(seat) = seat else {
            refused += 1;
            continue;
        };
        let gone = seat
            .gone(deadline + TICK + 1)
            .await
            .expect("seat never removed");
        if gone <= left + 2 {
            by_leave += 1;
        } else {
            assert!(
                (deadline..=deadline + TICK + 1).contains(&gone),
                "seat past its leave at {left} gone at {gone}, deadline {deadline}"
            );
            in_flight += 1;
        }
    }
    eprintln!("refused {refused}, removed by leave {by_leave}, in flight across leave {in_flight}");
    assert!(
        refused > 0 && by_leave > 0,
        "race never straddled the leave"
    );
}

/// The leave race's in-flight arm, made deterministic. Present the relay's
/// own grant re-signed with `nbf` past the leave's cutoff: to LiveKit that
/// is exactly a join that passed its revocation check before the tombstone
/// and registers after the leave. Identity, room and `buzz.deadline` are the
/// relay's. Control: the same claims at their minted `nbf` are refused, so
/// only the shifted `nbf` admits. The relay must keep it until its deadline
/// (leave changes no Buzz fact) and remove it within one tick after.
#[tokio::test]
#[ignore = "requires the pinned livekit-server and a LiveKit-enabled relay"]
async fn a_seat_registered_after_its_leave_retires_at_its_deadline() {
    let owner = Keys::generate();
    let ch = channel_with("127.0.0.1", &owner, "open").await;
    let grant = join("127.0.0.1", &owner, &ch).await.unwrap();
    let deadline = grant["deadline"].as_i64().unwrap();
    let left = now();
    huddle(
        "127.0.0.1",
        &owner,
        &ch,
        json!({"op": "leave", "admission": grant["admission"]}),
    )
    .await
    .unwrap();
    let mut c = claims(&grant);
    let sign = |c: &Value| {
        encode(
            &Header::default(),
            c,
            &EncodingKey::from_secret(secret().as_bytes()),
        )
        .unwrap()
    };
    assert!(
        Seat::open(&sign(&c), 120, true).await.is_none(),
        "control: the left admission's token still admits"
    );
    c["nbf"] = json!(left + 31);
    let seat = Seat::open(&sign(&c), 120, true)
        .await
        .expect("a token past the cutoff is refused");
    let (room, id) = (
        grant["room"].as_str().unwrap(),
        grant["identity"].as_str().unwrap(),
    );
    let p = participant(room, id)
        .await
        .expect("in-flight seat registered");
    assert_eq!(seat_deadline(&p), deadline);
    tokio::time::sleep(std::time::Duration::from_secs(
        (deadline - now() - 2).max(0) as u64,
    ))
    .await;
    assert!(
        participant(room, id).await.is_some(),
        "seat removed before its deadline"
    );
    let gone = seat
        .gone(deadline + TICK + 1)
        .await
        .expect("seat kept past its deadline");
    assert!(
        (deadline..=deadline + TICK + 1).contains(&gone),
        "left {left}, gone {gone}, deadline {deadline}"
    );
    eprintln!(
        "registered after leave; gone {} s after its deadline",
        gone - deadline
    );
}

/// p50 / p99 / max of `xs`.
fn spread(mut xs: Vec<i64>) -> (i64, i64, i64) {
    xs.sort_unstable();
    let at = |q: usize| xs[(xs.len() - 1) * q / 100];
    (at(50), at(99), xs[xs.len() - 1])
}

/// T1 and T2 under load (269c471e), both under 30 s. `LK_LOAD` seats (default
/// 200) in rooms of `LK_ROOM` (default 10) join in one burst, every one
/// admitted on the relay's default DB pool of 50, then hold their signal
/// connections together and never renew.
/// - T1, the revocation check to registration: an upper bound, the signal
///   connect's start (before LiveKit's check) to its JoinResponse.
/// - T2, a participant becoming invalid to its removal: `buzz.deadline` to
///   the seat's Leave, with every seat lapsing in the same few sweeps.
/// No seat may go before its deadline.
#[tokio::test]
#[ignore = "requires the pinned livekit-server and a LiveKit-enabled relay"]
async fn t1_and_t2_stay_under_30_seconds_under_load() {
    let n: usize = std::env::var("LK_LOAD").map_or(200, |v| v.parse().unwrap());
    let per: usize = std::env::var("LK_ROOM").map_or(10, |v| v.parse().unwrap());
    let rooms = futures_util::future::join_all((0..n.div_ceil(per)).map(|_| async {
        let owner = Keys::generate();
        let ch = channel_with("127.0.0.1", &owner, "open").await;
        (owner, ch)
    }))
    .await;
    let joins = futures_util::future::join_all((0..n).map(|i| {
        let ch = rooms[i / per].1.clone();
        let keys = if i % per == 0 {
            rooms[i / per].0.clone()
        } else {
            Keys::generate()
        };
        async move { join("127.0.0.1", &keys, &ch).await }
    }))
    .await;
    let refused: Vec<u16> = joins.iter().filter_map(|j| j.clone().err()).collect();
    assert!(
        refused.is_empty(),
        "{} of {n} burst joins refused: {refused:?}",
        refused.len()
    );
    let grants: Vec<Value> = joins.into_iter().map(Result::unwrap).collect();
    let seats = futures_util::future::join_all(grants.iter().map(|g| async move {
        let start = std::time::Instant::now();
        let seat = Seat::hold(g["token"].as_str().unwrap(), 120).await;
        (start.elapsed().as_millis() as i64, seat)
    }))
    .await;
    let mut t1 = Vec::new();
    let removals = seats.into_iter().zip(&grants).map(|((ms, seat), g)| {
        t1.push(ms);
        let deadline = g["deadline"].as_i64().unwrap();
        // Past `deadline + 25` LiveKit's own join timeout could explain a removal.
        async move { (deadline, seat.gone(deadline + 25).await) }
    });
    let mut t2 = Vec::new();
    for (deadline, gone) in futures_util::future::join_all(removals).await {
        let gone = gone.expect("seat never removed");
        assert!(
            gone >= deadline,
            "seat removed {} s before its deadline",
            deadline - gone
        );
        assert!(
            gone <= deadline + 25,
            "seat outlived its deadline by {} s",
            gone - deadline
        );
        t2.push(gone - deadline);
    }
    let ((a, b, c), (d, e, f)) = (spread(t1), spread(t2));
    eprintln!(
        "{n} seats: T1 p50 {a} ms, p99 {b} ms, max {c} ms; T2 p50 {d} s, p99 {e} s, max {f} s"
    );
    assert!(c < 30_000, "T1 max {c} ms");
    assert!(f < 30, "T2 max {f} s");
}
