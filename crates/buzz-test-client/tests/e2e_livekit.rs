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
//! Joins are checked through `/rtc/validate`, which runs the same auth
//! middleware (signature, revocation) and room checks as `/rtc` without
//! WebRTC.

use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{encode, EncodingKey, Header};
use serde_json::{json, Value};

fn lk_url() -> String {
    std::env::var("LIVEKIT_HTTP_URL").unwrap_or_else(|_| "http://127.0.0.1:7880".into())
}
const KEY: &str = "devkey";
const SECRET: &str = "secret";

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
        &EncodingKey::from_secret(SECRET.as_bytes()),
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
