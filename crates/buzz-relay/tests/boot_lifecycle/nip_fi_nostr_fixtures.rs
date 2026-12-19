//! Fixtures shared by management, live use and audio tests.
use super::*;

pub(super) async fn assert_read_served(socket: &mut Socket) {
    let id = uuid::Uuid::new_v4().simple().to_string();
    send(socket, json!(["REQ", &id, {"kinds": [0], "limit": 1}])).await;
    let frame = ws_frame(socket, |frame| frame[1] == id && frame[0] != "EVENT").await;
    assert_eq!(frame, json!(["EOSE", id]));
}

pub(super) fn agent_evidence(agent: &Keys, owner: &Keys) -> [String; 1] {
    let now = Timestamp::now().as_secs();
    agent_evidence_until(agent, owner, now, now + 120)
}

pub(super) fn agent_evidence_until(
    agent: &Keys,
    owner: &Keys,
    issued: u64,
    deadline: u64,
) -> [String; 1] {
    let scope = format!("kind={ASSERTION_KIND}&created_at<{deadline}");
    [carrier(&assertion(
        agent,
        A,
        issued,
        issued + 120,
        Some(delegation(owner, agent, &scope)),
    ))]
}

/// Every channel a relay subscribes to except the NIP-FI disconnect ones,
/// so the pod logging in as this user runs normally but never hears a
/// revocation. Pattern subscriptions must match an allowed pattern exactly.
const ALL_BUT_NIP_FI: &[&str] = &[
    "&buzz:*:conn-control",
    "&buzz:*:cache-invalidate",
    "&buzz:*:channel:*",
    "&buzz:*:global",
    "&buzz:*:addressed",
];

/// The earliest first backstop rescan: the 30 s poll jittered down by at
/// most 20%. Only a reconnect or lag requests an earlier one, and the
/// withheld pod hears no message to lag on. Every probe on it runs before
/// this, so nothing but the per-use read can refuse.
pub(super) const POLL_INTERVAL: Duration = Duration::from_secs(24);

/// A Redis login denied the NIP-FI disconnect channels, removed on drop.
pub(super) struct WithheldLogin {
    client: redis::Client,
    user: String,
    pub(super) url: String,
}

impl WithheldLogin {
    pub(super) async fn create(redis_url: &str) -> Self {
        let client = redis::Client::open(redis_url).unwrap();
        let user = format!("nip-fi-withheld-{}", uuid::Uuid::new_v4().simple());
        let password = uuid::Uuid::new_v4().simple().to_string();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let mut acl = redis::cmd("ACL");
        acl.arg("SETUSER")
            .arg(&user)
            .arg("on")
            .arg(format!(">{password}"))
            .arg("~*")
            .arg("+@all")
            .arg("resetchannels");
        for pattern in ALL_BUT_NIP_FI {
            acl.arg(pattern);
        }
        let mut url = url::Url::parse(redis_url).unwrap();
        url.set_username(&user).unwrap();
        url.set_password(Some(&password)).unwrap();
        let () = acl.query_async(&mut conn).await.unwrap();
        // Owns the user from here, so a failed probe below still deletes it.
        let withheld = Self {
            client,
            user,
            url: url.into(),
        };
        // The login runs, and cannot hear the revocation channel.
        let login = redis::Client::open(withheld.url.as_str()).unwrap();
        // The client library does not surface the NOPERM reply, so check by
        // behaviour: an allowed control channel delivers, the revocation
        // channel does not.
        let control = format!("buzz:{}:global", uuid::Uuid::new_v4().simple());
        let disconnect = buzz_pubsub::conn_control::NIP_FI_DISCONNECT_CHANNEL;
        let mut pubsub = login.get_async_pubsub().await.unwrap();
        let _ = pubsub.subscribe(disconnect).await;
        pubsub.subscribe(&control).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        for channel in [disconnect, control.as_str()] {
            let _: i64 = redis::cmd("PUBLISH")
                .arg(channel)
                .arg("probe")
                .query_async(&mut conn)
                .await
                .unwrap();
        }
        let mut messages = pubsub.on_message();
        let first = tokio::time::timeout(TIMEOUT, messages.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first.get_channel_name(),
            control,
            "withheld login heard {}",
            first.get_channel_name()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), messages.next())
                .await
                .is_err(),
            "withheld login heard a second message"
        );
        drop(messages);
        withheld
    }
}

impl Drop for WithheldLogin {
    fn drop(&mut self) {
        if let Ok(mut conn) = self.client.get_connection() {
            let _ = redis::cmd("ACL")
                .arg("DELUSER")
                .arg(&self.user)
                .exec(&mut conn);
        }
    }
}

/// Command times that never advance: each add is signed a second before
/// the previous command, and each removal repeats its add's time. The store
/// orders grants by generation, so neither can matter.
pub(super) struct Clock(std::cell::Cell<u64>);

impl Clock {
    pub(super) fn new() -> Self {
        Self(std::cell::Cell::new(Timestamp::now().as_secs()))
    }

    pub(super) fn next(&self, operation: u16) -> Timestamp {
        if operation == ADD {
            self.0.set(self.0.get() - 1);
        }
        Timestamp::from_secs(self.0.get())
    }
}

pub(super) async fn generation(community: &Community, key: &Keys) -> Option<i64> {
    let database_url = std::env::var("DATABASE_URL").unwrap();
    let pool = sqlx::PgPool::connect(&database_url).await.unwrap();
    sqlx::query_scalar(
        "SELECT generation FROM nip_fi_virtual_grants WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(community.id.as_uuid())
    .bind(key.public_key().as_bytes().as_slice())
    .fetch_optional(&pool)
    .await
    .unwrap()
    .flatten()
}

pub(super) const SCHEDULING: &[(&str, &str)] = &[
    ("BUZZ_SCHEDULED_SENDS_ACCEPTING", "true"),
    ("BUZZ_SCHEDULED_SENDS_ENABLED", "true"),
];

pub(super) fn schedule_instruction(
    author: &Keys,
    channel: &str,
    due: u64,
    text: &str,
) -> (String, Event, Event) {
    let message = EventBuilder::new(Kind::Custom(9), text)
        .tag(tag(["h", channel]))
        .custom_created_at(Timestamp::from_secs(due))
        .sign_with_keys(author)
        .unwrap();
    let schedule_id = uuid::Uuid::new_v4().simple().to_string();
    let instruction = EventBuilder::new(
        Kind::Custom(30360),
        serde_json::to_string(&message).unwrap(),
    )
    .tags([
        tag(["d", &schedule_id]),
        tag(["not_before", &due.to_string()]),
        tag(["generation", "1"]),
    ])
    .sign_with_keys(author)
    .unwrap();
    (schedule_id, message, instruction)
}

pub(super) async fn assert_scheduled_owner_grant(
    pool: &sqlx::PgPool,
    community: &Community,
    signer: &Keys,
    schedule_id: &str,
) -> i64 {
    let (stored_gen, stored_owner, active_gen): (Option<i64>, Option<Vec<u8>>, Option<i64>) =
        sqlx::query_as(
            "SELECT s.virtual_grant_generation, s.owner, g.generation
             FROM scheduled_sends s
             LEFT JOIN nip_fi_virtual_grants g
               ON g.community_id = s.community_id AND g.pubkey = $4
             WHERE s.community_id = $1 AND s.author = $2 AND s.schedule_id = $3",
        )
        .bind(community.id.as_uuid())
        .bind(signer.public_key().as_bytes().as_slice())
        .bind(schedule_id)
        .bind(community.owner.public_key().as_bytes().as_slice())
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("read schedule {schedule_id}: {e}"));
    let active = active_gen.unwrap_or_else(|| panic!("no active grant for {schedule_id}"));
    assert_eq!(
        stored_gen,
        Some(active),
        "schedule {schedule_id} must capture the active grant generation"
    );
    let expected_owner_bytes = (signer.public_key() != community.owner.public_key())
        .then(|| community.owner.public_key().to_bytes().to_vec());
    assert_eq!(
        stored_owner, expected_owner_bytes,
        "schedule {schedule_id} owner mismatch"
    );
    active
}
