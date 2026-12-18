use super::*;
use crate::handlers::group_state_postgres_tests::{create_channel, http_auth};
use crate::handlers::ingest::ingest_event;
use buzz_core::{CommunityId, TenantContext};
use buzz_db::personal_read::{Follow, IntentOutcome, ReadIntent, ReadState, ReadTarget};
use nostr::{EventBuilder, EventId, Keys, Kind, Tag};
use uuid::Uuid;

/// A reader in two channels, `muted` (which the test mutes) and `open`, with a
/// phone lease that matches every message in both, so only the reader's
/// `/buzz/v1` read state decides what wakes. `sender` writes every message.
/// The lease says it can take the skips (`skip_aware`) unless the test builds
/// the room without it.
struct Room {
    state: Arc<crate::state::AppState>,
    community: CommunityId,
    tenant: TenantContext,
    reader: Keys,
    sender: Keys,
    muted: Uuid,
    open: Uuid,
    skip_aware: bool,
}

impl Room {
    async fn new() -> Self {
        Self::with_lease_capability(true).await
    }

    async fn with_lease_capability(skip_aware: bool) -> Self {
        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let host = format!("push-v1-mutes-{}.local", Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = TenantContext::resolved(community, &host);
        let sender = Keys::generate();
        let muted = create_channel(&state, &tenant, &sender, &[]).await;
        let open = create_channel(&state, &tenant, &sender, &[]).await;
        let room = Self {
            state,
            community,
            tenant,
            reader: Keys::generate(),
            sender,
            muted,
            open,
            skip_aware,
        };
        room.join_and_lease().await;
        room
    }

    /// Match the database created by scripts/postgres-test-wrapper.sh for
    /// this exact test attempt before taking an exclusive lock or changing DDL.
    async fn assert_private_database(&self) {
        use sha2::{Digest, Sha256};
        let identity = [
            "NEXTEST_RUN_ID",
            "NEXTEST_BINARY_ID",
            "NEXTEST_TEST_NAME",
            "NEXTEST_ATTEMPT_ID",
        ]
        .map(|name| std::env::var(name).expect("run with scripts/postgres-test-run.sh"))
        .join(":");
        let hash = hex::encode(Sha256::digest(identity.as_bytes()));
        let database: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(self.state.db.pool())
            .await
            .unwrap();
        assert_eq!(database, format!("buzz_nt_{}", &hash[..24]));
    }

    async fn join_and_lease(&self) {
        let reader = self.reader.public_key().to_bytes();
        for channel in [self.muted, self.open] {
            self.state
                .db
                .add_member(
                    Scope::Channel(self.community, channel),
                    &reader,
                    buzz_core::channel::MemberRole::Member,
                    None,
                )
                .await
                .expect("add reader");
        }
        let subscriptions = serde_json::json!([{
            "filter": {"kinds": [9], "#h": [self.muted.to_string(), self.open.to_string()]},
            "class": "default",
        }]);
        let outcome = buzz_db::push::replace_active_lease(
            self.state.db.pool(),
            self.community,
            &reader,
            "phone",
            buzz_db::push::LeaseVersion {
                source_event_id: &[1; 32],
                source_created_at: 10,
                generation: 1,
                expires_at: i64::MAX / 2,
            },
            buzz_db::push::ActiveLease {
                endpoint_hash: &[42; 32],
                endpoint_grant: "opaque-grant",
                max_class: "default",
                subscriptions: &subscriptions,
                skip_aware: self.skip_aware,
            },
        )
        .await
        .expect("activate lease");
        assert_eq!(outcome, buzz_db::push::ReplaceLeaseOutcome::Accepted);
    }

    /// A kind-9 message in `channel`, replying to `root` when given, and
    /// tagging the reader with `p` when `tag_me`.
    fn message(&self, channel: Uuid, root: Option<EventId>, tag_me: bool) -> nostr::Event {
        let reply = root.map(|root| Tag::parse(["e", &root.to_hex(), "", "reply"]).unwrap());
        self.message_with(channel, reply.into_iter().chain(self.mention(tag_me)))
    }

    /// An agents-only (`["audience","agents"]`) top-level message in
    /// `channel`, tagging the reader when `tag_me`.
    fn agents_only(&self, channel: Uuid, tag_me: bool) -> nostr::Event {
        let audience = Tag::parse(["audience", "agents"]).unwrap();
        self.message_with(
            channel,
            std::iter::once(audience).chain(self.mention(tag_me)),
        )
    }

    fn mention(&self, tag_me: bool) -> Option<Tag> {
        tag_me.then(|| Tag::public_key(self.reader.public_key()))
    }

    /// A kind-9 message in `channel` with `tags`. Each has its own content, so
    /// two built in the same second never share an id.
    fn message_with(&self, channel: Uuid, tags: impl IntoIterator<Item = Tag>) -> nostr::Event {
        EventBuilder::new(Kind::Custom(9), Uuid::new_v4().to_string())
            .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
            .tags(tags)
            .sign_with_keys(&self.sender)
            .unwrap()
    }

    /// Store a top-level message in `channel` and return its id.
    async fn root(&self, channel: Uuid) -> EventId {
        let event = self.message(channel, None, false);
        let id = event.id;
        self.ingest(event).await;
        id
    }

    async fn ingest(&self, event: nostr::Event) {
        ingest_event(&self.state, &self.tenant, event, http_auth(&self.sender))
            .await
            .expect("ingest message");
    }

    /// The reader posts in `channel`, replying to `root` when given, and the
    /// id of what they posted. A reply makes them part of that thread.
    async fn post_as_reader(&self, channel: Uuid, root: Option<EventId>) -> EventId {
        let reply = root.map(|root| Tag::parse(["e", &root.to_hex(), "", "reply"]).unwrap());
        let event = EventBuilder::new(Kind::Custom(9), Uuid::new_v4().to_string())
            .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
            .tags(reply)
            .sign_with_keys(&self.reader)
            .unwrap();
        let id = event.id;
        ingest_event(&self.state, &self.tenant, event, http_auth(&self.reader))
            .await
            .expect("ingest reader's message");
        id
    }

    /// Move the reader's last part in the thread at `root` to `seconds` ago.
    /// Fails unless the activity writer already recorded that part.
    async fn took_part(&self, root: EventId, seconds: i64) {
        let moved = sqlx::query(
            "UPDATE personal_read_frontiers SET engaged_at = now() - make_interval(secs => $4) \
             WHERE community_id = $1 AND actor = $2 AND root_id = $3 AND engaged_at IS NOT NULL",
        )
        .bind(self.community.as_uuid())
        .bind(self.reader.public_key().to_bytes().as_slice())
        .bind(root.as_bytes().as_slice())
        .bind(seconds as f64)
        .execute(self.state.db.pool())
        .await
        .expect("age the reader's part in it");
        assert_eq!(moved.rows_affected(), 1, "the reader took part in {root}");
    }

    /// Mute `channel`'s timeline, or the thread at `root` in it.
    async fn mute(&self, channel: Uuid, root: Option<EventId>) {
        self.apply(ReadIntent::SetState {
            target: target(channel, root),
            state: ReadState::Muted,
        })
        .await;
    }

    async fn follow(&self, channel: Uuid, root: EventId, follow: Follow) {
        self.apply(ReadIntent::SetFollow {
            target: target(channel, Some(root)),
            follow,
        })
        .await;
    }

    async fn apply(&self, intent: ReadIntent) {
        let outcome = self
            .state
            .db
            .apply_personal_read_intent(
                Scope::User(self.community, self.reader.public_key()),
                &intent,
            )
            .await
            .expect("apply intent")
            .outcome;
        assert_eq!(outcome, IntentOutcome::Applied, "{intent:?}");
    }

    /// The stored `events` as one claimed match batch, as the matcher sees it.
    async fn batch(&self, events: &[&nostr::Event]) -> buzz_db::push::ClaimedMatchBatch {
        let mut jobs = Vec::new();
        for event in events {
            let stored = self
                .state
                .db
                .get_event_by_id(Scope::Community(self.community), event.id.as_bytes())
                .await
                .expect("load message")
                .expect("stored message");
            jobs.push(buzz_db::push::BatchedMatch {
                event: stored,
                attempt: 1,
            });
        }
        buzz_db::push::ClaimedMatchBatch {
            retry_targets: Default::default(),
            community: self.community,
            claim_id: Uuid::new_v4(),
            jobs,
        }
    }

    /// A wake for the reader queued for `event`, as the delivery worker claims
    /// it.
    fn queued_wake(&self, event: &nostr::Event, channel: Uuid) -> buzz_db::push::ClaimedWake {
        buzz_db::push::ClaimedWake {
            community: self.community,
            id: Uuid::new_v4(),
            source: None,
            claim_id: Uuid::new_v4(),
            event_id: event.id.as_bytes().to_vec(),
            channel_id: Some(channel),
            author: self.reader.public_key().to_bytes().to_vec(),
            installation_id: "phone".into(),
            lease_generation: 1,
            endpoint_grant: "opaque-grant".into(),
            class: "default".into(),
            skip_aware: self.skip_aware,
            expires_at: i64::MAX / 2,
            queued_at: chrono::Utc::now(),
            attempt: 1,
        }
    }

    async fn insert_claim(&self, wake: &buzz_db::push::ClaimedWake) {
        sqlx::query("INSERT INTO push_wake_outbox (community_id, id, author, installation_id,
            lease_generation, endpoint_hash, event_id, class, expires_at, state, claim_id, lease_until)
            VALUES ($1,$2,$3,'phone',1,$4,$5,'default',$6,'sending',$7,now()+interval '1 minute')")
            .bind(self.community.as_uuid()).bind(wake.id).bind(&wake.author).bind([42u8;32].as_slice())
            .bind(&wake.event_id).bind(wake.expires_at).bind(wake.claim_id)
            .execute(self.state.db.pool()).await.unwrap();
    }

    /// Whether the delivery worker's send-time check still lets `wake` out,
    /// with the mutes flag set to `enabled`.
    async fn sends(&self, wake: &buzz_db::push::ClaimedWake, enabled: bool) -> bool {
        self.sends_with(wake, enabled, false).await
    }

    /// Whether the delivery worker's send-time check still lets `wake` out,
    /// with the mutes and agents-only settings as given.
    async fn sends_with(
        &self,
        wake: &buzz_db::push::ClaimedWake,
        mutes: bool,
        agents_only: bool,
    ) -> bool {
        let mut state = (*self.state).clone();
        let config = Arc::make_mut(&mut state.config);
        config.push_v1_mutes_enabled = mutes;
        config.push_skip_agents_only_enabled = agents_only;
        self.insert_claim(wake).await;
        let sends = prepare_delivery(&state, wake, &mut Duration::from_millis(250))
            .await
            .is_some();
        sqlx::query("DELETE FROM push_wake_outbox WHERE community_id=$1 AND id=$2")
            .bind(self.community.as_uuid())
            .bind(wake.id)
            .execute(state.db.pool())
            .await
            .unwrap();
        sends
    }

    /// Check which of `cases` (label, message, its channel, sends with the
    /// flag on) the delivery worker's send-time check lets out, with the flag
    /// on and then off; with it off every wake goes out.
    async fn assert_sends(&self, cases: &[(&str, nostr::Event, Uuid, bool)]) {
        for enabled in [true, false] {
            let mut sent = Vec::new();
            for (label, event, channel, _) in cases {
                let wake = self.queued_wake(event, *channel);
                sent.push((*label, self.sends(&wake, enabled).await));
            }
            let expected: Vec<(&str, bool)> = cases
                .iter()
                .map(|(label, _, _, sends)| (*label, *sends || !enabled))
                .collect();
            assert_eq!(sent, expected, "push_v1_mutes_enabled={enabled}");
        }
    }

    /// Check which of `cases` (label, stored message, wakes with the setting
    /// on) wake the reader through the matcher, with `setting` on and then
    /// off; with it off every message wakes.
    async fn assert_wakes(&self, cases: &[(&str, nostr::Event, bool)], setting: Setting) {
        let events: Vec<&nostr::Event> = cases.iter().map(|(_, event, _)| event).collect();
        let batch = self.batch(&events).await;
        for enabled in [true, false] {
            let (mutes, agents_only) = match setting {
                Setting::Mutes => (enabled, false),
                Setting::AgentsOnly => (false, enabled),
            };
            let woken: Vec<(&str, bool)> = cases
                .iter()
                .map(|(label, _, _)| *label)
                .zip(self.wakes(&batch, mutes, agents_only).await)
                .collect();
            let expected: Vec<(&str, bool)> = cases
                .iter()
                .map(|(label, _, wakes)| (*label, *wakes || !enabled))
                .collect();
            assert_eq!(woken, expected, "{setting:?} enabled={enabled}");
        }
    }

    /// Which jobs in `batch` wake the reader, through the matcher's own
    /// context load and batch match, with the mutes and agents-only settings
    /// as given.
    async fn wakes(
        &self,
        batch: &buzz_db::push::ClaimedMatchBatch,
        mutes: bool,
        agents_only: bool,
    ) -> Vec<bool> {
        let mut state = (*self.state).clone();
        let config = Arc::make_mut(&mut state.config);
        config.push_v1_mutes_enabled = mutes;
        config.push_skip_agents_only_enabled = agents_only;
        let context = load_match_context(&state, batch)
            .await
            .expect("match context");
        let mut pending = suppression::PendingMutes::new();
        let matches = match_batch(batch, &context, &mut pending);
        let resolved = suppression::resolve_mutes(
            &state,
            batch.community,
            pending,
            Utc::now() + TimeDelta::seconds(30),
        )
        .await;
        batch
            .jobs
            .iter()
            .zip(matches)
            .map(|(job, matched)| {
                !matched.expect("match").is_empty()
                    || resolved
                        .iter()
                        .any(|wake| wake.event_id == job.event.event.id.as_bytes().as_slice())
            })
            .collect()
    }
}

/// The push setting a test turns on and off.
#[derive(Debug, Clone, Copy)]
enum Setting {
    /// `push_v1_mutes_enabled`.
    Mutes,
    /// `push_skip_agents_only_enabled`.
    AgentsOnly,
}

fn target(channel: Uuid, root: Option<EventId>) -> ReadTarget {
    ReadTarget {
        channel_id: channel,
        root_id: root.map(|root| root.to_hex()),
    }
}

/// A lease author's `/buzz/v1` mutes and follows on real rows, through the
/// matcher's own context load. With `push_v1_mutes_enabled`, a message wakes
/// no one where every scope it sits in is quiet for the reader: a muted
/// channel's top-level message, a reply in a muted or unfollowed thread, and a
/// reply in a muted channel's thread the reader does not follow. A message
/// that tags the reader still wakes them. A followed thread, also inside a
/// muted channel, and an unmuted channel still wake. With the flag off, every
/// one of them wakes, as before.
/// Mutations: skip the mention exemption → RED (the tagged rows stop waking);
/// read only the channel row → RED (the unfollowed and muted thread replies
/// wake); drop the follow override → RED (the followed thread in the muted
/// channel stops waking); keep channel mutes out of threads → RED (the default
/// thread in the muted channel wakes); ignore the flag → RED (flag-off rows go
/// quiet).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn v1_mutes_and_unfollows_stop_wakes_except_mentions() {
    let room = Room::new().await;
    let (muted, open) = (room.muted, room.open);
    let unfollowed = room.root(open).await;
    let muted_thread = room.root(open).await;
    let followed = room.root(open).await;
    let default_in_muted = room.root(muted).await;
    let followed_in_muted = room.root(muted).await;
    // (label, message, wakes with the flag on)
    let cases = [
        ("muted channel", room.message(muted, None, false), false),
        (
            "muted channel, tags me",
            room.message(muted, None, true),
            true,
        ),
        ("open channel", room.message(open, None, false), true),
        (
            "unfollowed reply",
            room.message(open, Some(unfollowed), false),
            false,
        ),
        (
            "unfollowed reply, tags me",
            room.message(open, Some(unfollowed), true),
            true,
        ),
        (
            "muted thread reply",
            room.message(open, Some(muted_thread), false),
            false,
        ),
        (
            "followed reply",
            room.message(open, Some(followed), false),
            true,
        ),
        (
            "default thread in muted channel",
            room.message(muted, Some(default_in_muted), false),
            false,
        ),
        (
            "default thread in muted channel, tags me",
            room.message(muted, Some(default_in_muted), true),
            true,
        ),
        (
            "followed thread in muted channel",
            room.message(muted, Some(followed_in_muted), false),
            true,
        ),
    ];
    for (_, event, _) in &cases {
        room.ingest(event.clone()).await;
    }
    room.mute(muted, None).await;
    room.follow(open, unfollowed, Follow::Unfollowed).await;
    room.mute(open, Some(muted_thread)).await;
    room.follow(open, followed, Follow::Followed).await;
    room.follow(muted, followed_in_muted, Follow::Followed)
        .await;

    room.assert_wakes(&cases, Setting::Mutes).await;
}

/// A wake queued before the reader muted its scope is held back at send time:
/// mute state bumps no lease generation, so only this check sees it. A
/// mention still goes out, in any letter case, and with the flag off
/// everything does.
/// Mutations: drop the send-time check → RED (the plain replies send); skip
/// its mention exemption → RED (the tagged reply is held back); compare the
/// mention case-sensitively → RED (the uppercase one is held back); skip its flag
/// check → RED (flag-off rows are held back).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_mute_after_matching_holds_back_queued_wakes_except_mentions() {
    let room = Room::new().await;
    let (muted, open) = (room.muted, room.open);
    let thread = room.root(open).await;
    let in_muted = room.root(muted).await;
    let followed_in_muted = room.root(muted).await;
    let upper = room.reader.public_key().to_hex().to_uppercase();
    let shouted = room.message_with(muted, [Tag::parse(["p", &upper]).unwrap()]);
    // (label, message, its channel, sends with the flag on)
    let cases = [
        (
            "muted thread reply",
            room.message(open, Some(thread), false),
            open,
            false,
        ),
        (
            "muted thread reply, tags me",
            room.message(open, Some(thread), true),
            open,
            true,
        ),
        ("open channel", room.message(open, None, false), open, true),
        (
            "muted channel",
            room.message(muted, None, false),
            muted,
            false,
        ),
        ("muted channel, tags me uppercase", shouted, muted, true),
        (
            "thread in muted channel",
            room.message(muted, Some(in_muted), false),
            muted,
            false,
        ),
        (
            "followed thread in muted channel",
            room.message(muted, Some(followed_in_muted), false),
            muted,
            true,
        ),
    ];
    for (_, event, _, _) in &cases {
        room.ingest(event.clone()).await;
    }
    room.mute(open, Some(thread)).await;
    room.mute(muted, None).await;
    room.follow(muted, followed_in_muted, Follow::Followed)
        .await;

    room.assert_sends(&cases).await;
}

/// In a muted channel, a thread the reader took part in within the activity
/// list's 30-day horizon stays awake, as a followed one does; one they last
/// took part in just past it goes quiet, and a muted thread stays muted
/// however recently they took part. Checked through the matcher's context
/// load and the send-time check, on the part the activity writer recorded
/// when the reader replied. A thread they took part in where they muted
/// nothing adds no row to the read, and a probe outside the read's scope
/// reads nothing.
/// Mutations: drop the taken-part rule → RED (just inside goes quiet); drop
/// its window → RED (just past wakes); let a muted thread's part keep it awake
/// → RED (the muted thread wakes); read taken-part rows in unmuted channels →
/// RED (the open thread is read); drop the scope fence → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_thread_taken_part_in_lately_stays_awake_in_a_muted_channel() {
    buzz_db::activity::set_writer_enabled(true);
    let room = Room::new().await;
    let muted = room.muted;
    let inside = room.root(muted).await;
    let outside = room.root(muted).await;
    let muted_thread = room.root(muted).await;
    for root in [inside, outside, muted_thread] {
        room.post_as_reader(muted, Some(root)).await;
    }
    let open_thread = room.root(room.open).await;
    room.post_as_reader(room.open, Some(open_thread)).await;
    let open_reply = room.message(room.open, Some(open_thread), false);
    room.ingest(open_reply.clone()).await;
    // (label, message, its channel, wakes with the flag on)
    let cases = [
        ("took part just inside 30 days", inside, true),
        ("took part just past 30 days", outside, false),
        ("took part, thread muted", muted_thread, false),
    ]
    .map(|(label, root, wakes)| (label, room.message(muted, Some(root), false), muted, wakes));
    for (_, event, _, _) in &cases {
        room.ingest(event.clone()).await;
    }
    assert!(buzz_db::activity::flush_pending(std::time::Duration::from_secs(10)).await);
    let hour = 60 * 60;
    room.took_part(inside, buzz_db::activity::HORIZON_SECONDS - hour)
        .await;
    room.took_part(outside, buzz_db::activity::HORIZON_SECONDS + hour)
        .await;
    room.mute(muted, None).await;
    room.mute(muted, Some(muted_thread)).await;

    let matched = cases
        .clone()
        .map(|(label, event, _, wakes)| (label, event, wakes));
    room.assert_wakes(&matched, Setting::Mutes).await;
    room.assert_sends(&cases).await;

    let reader = room.reader.public_key().to_bytes().to_vec();
    let probes: Vec<buzz_db::push::ReadStateProbe> = cases
        .iter()
        .map(|(_, event, channel, _)| (*channel, event))
        .chain([(room.open, &open_reply)])
        .map(|(channel_id, event)| buzz_db::push::ReadStateProbe {
            channel_id,
            event_id: event.id.as_bytes().to_vec(),
            actor: reader.clone(),
        })
        .collect();
    let read = room
        .state
        .db
        .push_read_state(
            Scope::Channels(room.community, vec![muted, room.open]),
            &probes,
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .expect("read state");
    let awake: Vec<&[u8]> = read.awake.iter().map(|(_, _, root)| &root[..]).collect();
    assert_eq!(awake, [inside.as_bytes().as_slice()], "only where muted");
    assert!(!read.muted.is_empty(), "the muted channel's rows are read");
    let fenced = room
        .state
        .db
        .push_read_state(
            Scope::Channels(room.community, vec![room.open]),
            &probes,
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .expect("fenced read state");
    assert!(
        fenced.muted.is_empty() && fenced.awake.is_empty(),
        "a probe outside the scope's channels reads nothing"
    );
}

/// In a muted channel, a reply to the reader's own message wakes them before
/// the activity writer has recorded their part in the thread (here aged past
/// the horizon, so only the reply itself can keep the thread awake). An
/// agents-only reply makes no one part of a thread, so it stays quiet.
/// Checked through the matcher's context load and the send-time check. A
/// stored reply whose tags are not an array still reads, as the activity
/// code reads them. Mutations: drop the answer rule → RED (the answer goes
/// quiet); drop its agents-only check → RED (the agents-only answer wakes);
/// drop the tags array guard → RED (the read fails).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_reply_to_the_readers_message_wakes_them_in_a_muted_channel() {
    buzz_db::activity::set_writer_enabled(true);
    let room = Room::new().await;
    let muted = room.muted;
    let mine = room.post_as_reader(muted, None).await;
    let answer = Tag::parse(["e", &mine.to_hex(), "", "reply"]).unwrap();
    let agents = Tag::parse(["audience", "agents"]).unwrap();
    // (label, message, its channel, wakes with the flag on)
    let cases = [
        ("answers me", room.message(muted, Some(mine), false), true),
        (
            "agents-only answer",
            room.message_with(muted, [answer, agents]),
            false,
        ),
    ]
    .map(|(label, event, wakes)| (label, event, muted, wakes));
    for (_, event, _, _) in &cases {
        room.ingest(event.clone()).await;
    }
    assert!(buzz_db::activity::flush_pending(std::time::Duration::from_secs(10)).await);
    room.took_part(mine, buzz_db::activity::HORIZON_SECONDS + 60 * 60)
        .await;
    room.mute(muted, None).await;

    let matched = cases
        .clone()
        .map(|(label, event, _, wakes)| (label, event, wakes));
    room.assert_wakes(&matched, Setting::Mutes).await;
    room.assert_sends(&cases).await;

    let odd = room.message(muted, Some(mine), false);
    room.ingest(odd.clone()).await;
    sqlx::query("UPDATE events SET tags = '{}'::jsonb WHERE community_id = $1 AND id = $2")
        .bind(room.community.as_uuid())
        .bind(odd.id.as_bytes().as_slice())
        .execute(room.state.db.pool())
        .await
        .expect("store tags that are not an array");
    let probe = buzz_db::push::ReadStateProbe {
        channel_id: muted,
        event_id: odd.id.as_bytes().to_vec(),
        actor: room.reader.public_key().to_bytes().to_vec(),
    };
    let read = room
        .state
        .db
        .push_read_state(
            Scope::Channels(room.community, vec![muted]),
            &[probe],
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .expect("read state with tags that are not an array");
    assert_eq!(
        read.replies[odd.id.as_bytes().as_slice()].answers,
        Some(room.reader.public_key().to_bytes().to_vec()),
        "the reply still answers the reader"
    );
}

/// With `push_skip_agents_only_enabled`, through the matcher's own context
/// load, an agents-only message wakes the reader only when it tags them; with
/// the setting off it wakes as before, and other messages are untouched.
/// Mutation: ignore the setting in the context load → RED (flag-off
/// agents-only stays quiet, or flag-on wakes).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn agents_only_messages_wake_only_whom_they_tag_when_enabled() {
    let room = Room::new().await;
    let open = room.open;
    // (label, message, wakes with the setting on)
    let cases = [
        ("plain", room.message(open, None, false), true),
        ("agents-only", room.agents_only(open, false), false),
        ("agents-only, tags me", room.agents_only(open, true), true),
    ];
    for (_, event, _) in &cases {
        room.ingest(event.clone()).await;
    }
    room.assert_wakes(&cases, Setting::AgentsOnly).await;
}

/// The agents-only rule turned on after the matcher queued a wake still holds
/// it back at send time, by the matcher's own rule: an agents-only message
/// goes quiet unless it tags the reader, and an agents-only thread title goes
/// quiet even though it tags them. With mutes off, a mute the reader set
/// holds nothing back. Mutations: drop the agents-only rule from the
/// send-time check → RED (the plain agents-only wake sends); drop its title
/// rule → RED (the title sends); drop its mention exemption → RED (the
/// tagged agents-only wake is held back); read the mute with mutes off → RED
/// (the muted channel's message is held back).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn agents_only_turned_on_after_matching_holds_back_queued_wakes() {
    let room = Room::new().await;
    let open = room.open;
    let title = room.message_with(
        open,
        [
            Tag::parse(["audience", "agents"]).unwrap(),
            Tag::parse(["thread-title", "1"]).unwrap(),
            Tag::public_key(room.reader.public_key()),
        ],
    );
    // (label, message, its channel, sends once the setting is on)
    let cases = [
        ("plain", room.message(open, None, false), open, true),
        ("agents-only", room.agents_only(open, false), open, false),
        (
            "agents-only, tags me",
            room.agents_only(open, true),
            open,
            true,
        ),
        ("agents-only title, tags me", title, open, false),
        (
            "muted channel, mutes off",
            room.message(room.muted, None, false),
            room.muted,
            true,
        ),
    ];
    for (_, event, _, _) in &cases {
        room.ingest(event.clone()).await;
    }
    room.mute(room.muted, None).await;
    let events: Vec<&nostr::Event> = cases.iter().map(|(_, event, _, _)| event).collect();
    let matched = room.wakes(&room.batch(&events).await, false, false).await;
    let mut sent = Vec::new();
    for (label, event, channel, _) in &cases {
        let wake = room.queued_wake(event, *channel);
        sent.push((*label, room.sends_with(&wake, false, true).await));
    }
    let expected: Vec<(&str, bool)> = cases
        .iter()
        .map(|(label, _, _, sends)| (*label, *sends))
        .collect();
    assert_eq!(
        (matched, sent),
        (vec![true; cases.len()], expected),
        "matched with the setting off, then sent with it on"
    );
}

/// Both skips apply only to a lease that says it can take them (NIP-PL
/// `skip_aware`), at match time and at send time. With both settings on and
/// the same mute, a skip-aware lease loses the muted message and the
/// agents-only one, and its queued wake for the muted message is held back;
/// a lease without the capability, as every phone sends today, keeps all of
/// them. A queued wake whose message is gone sends nothing for the skip-aware
/// lease. Mutations: read every lease as skip-aware at match time → RED
/// (the older lease stops waking); read none as skip-aware → RED (the
/// skip-aware lease wakes); drop the send gate → RED (the older lease's
/// queued wake is held back); send a gone message → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn only_a_skip_aware_lease_loses_wakes_to_mutes_and_agents_only() {
    for skip_aware in [true, false] {
        let room = Room::with_lease_capability(skip_aware).await;
        let (muted, open) = (room.muted, room.open);
        let muted_message = room.message(muted, None, false);
        let agents_only = room.agents_only(open, false);
        let plain = room.message(open, None, false);
        for event in [&muted_message, &agents_only, &plain] {
            room.ingest(event.clone()).await;
        }
        room.mute(muted, None).await;

        let batch = room.batch(&[&muted_message, &agents_only, &plain]).await;
        let gone = room.message(open, None, false);
        let sent = [
            room.sends(&room.queued_wake(&muted_message, muted), true)
                .await,
            room.sends(&room.queued_wake(&plain, open), true).await,
            room.sends(&room.queued_wake(&gone, open), true).await,
        ];
        assert_eq!(
            (room.wakes(&batch, true, true).await, sent),
            (
                vec![!skip_aware, !skip_aware, true],
                [!skip_aware, true, false],
            ),
            "skip_aware={skip_aware}: matcher (muted, agents-only, plain), \
             then send (muted, plain, gone)"
        );
    }
}

/// A lease renewed by a relay built before the opt-in's generation was
/// stored keeps its earlier opt-in in the row, but the renewal raised the
/// generation, so the matcher no longer treats the lease as skip-aware and
/// its muted message wakes again. Mutation: read the stored opt-in without
/// its generation → RED (the muted message stays quiet).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_older_relays_renewal_makes_the_lease_wake_for_everything_again() {
    let room = Room::new().await;
    let muted_message = room.message(room.muted, None, false);
    room.ingest(muted_message.clone()).await;
    room.mute(room.muted, None).await;
    let batch = room.batch(&[&muted_message]).await;
    let before = room.wakes(&batch, true, false).await;
    sqlx::query(
        "UPDATE push_leases SET generation = generation + 1, updated_at = now() \
         WHERE community_id = $1 AND author = $2",
    )
    .bind(room.community.as_uuid())
    .bind(room.reader.public_key().to_bytes().as_slice())
    .execute(room.state.db.pool())
    .await
    .expect("renew the way an older relay does");
    let after = room.wakes(&batch, true, false).await;
    assert_eq!(
        (before, after),
        (vec![false], vec![true]),
        "opted in, then after an older relay's renewal"
    );
}

/// A wake whose claim ran out while the worker held it (the send-time checks
/// took too long) is still owed: the worker leaves it rather than failing it,
/// and the next claim takes it under the same id. Mutation: fail the wake on
/// an expired claim → RED (the next claim finds nothing).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_wake_whose_claim_ran_out_is_left_for_the_next_claim() {
    let room = Room::new().await;
    room.assert_private_database().await;
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    sqlx::query(
        "INSERT INTO push_wake_outbox (community_id, author, installation_id, \
             lease_generation, endpoint_hash, event_id, class, expires_at) \
         VALUES ($1, $2, 'phone', 1, $3, $4, 'default', $5)",
    )
    .bind(room.community.as_uuid())
    .bind(room.reader.public_key().to_bytes().as_slice())
    .bind([42u8; 32].as_slice())
    .bind(event.id.as_bytes().as_slice())
    .bind(i64::MAX / 2)
    .execute(room.state.db.pool())
    .await
    .expect("queue wake");
    let claim = |until| {
        room.state
            .db
            .claim_due_push_wakes(Scope::Community(room.community), 10, until)
    };
    let mut ids = std::collections::HashSet::new();
    let http = reqwest::Client::new();
    for _ in 1..MAX_ATTEMPTS {
        let held = claim(chrono::Utc::now() - chrono::TimeDelta::seconds(1))
            .await
            .unwrap();
        assert_eq!(held.len(), 1);
        for wake in held {
            ids.insert(wake.id);
            deliver_one(&room.state, &http, wake, &mut Duration::from_millis(250)).await;
        }
    }
    let mut next = claim(chrono::Utc::now() + chrono::TimeDelta::seconds(60))
        .await
        .unwrap();
    let wake = next.pop().unwrap();
    assert_eq!(ids, std::collections::HashSet::from([wake.id]));
    assert_eq!(wake.attempt, 1);

    // Make only the optional join fail in this test's private database.
    sqlx::query("ALTER TABLE personal_read_frontiers RENAME TO unavailable_frontiers")
        .execute(room.state.db.pool())
        .await
        .unwrap();
    let mut state = (*room.state).clone();
    let config = Arc::make_mut(&mut state.config);
    config.push_v1_mutes_enabled = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    config.push_gateway_delivery_url = Some(
        format!("http://{}/deliver", listener.local_addr().unwrap())
            .parse()
            .unwrap(),
    );
    let app = axum::Router::new().route(
        "/deliver",
        axum::routing::post(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let id = wake.id;
    deliver_one(&state, &http, wake, &mut Duration::from_millis(250)).await;
    server.abort();
    let result: (String, i32) = sqlx::query_as(
        "SELECT state, attempts FROM push_wake_outbox WHERE community_id=$1 AND id=$2",
    )
    .bind(room.community.as_uuid())
    .bind(id)
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(
        result,
        ("pending".into(), 1),
        "the first gateway 503 still gets a retry"
    );
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn failed_mute_lookup_rechecks_revoked_membership_before_send() {
    revoked_during_mute_lookup(true).await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn successful_mute_lookup_rechecks_revoked_membership_before_send() {
    revoked_during_mute_lookup(false).await;
}

tokio::task_local! {
    static MATCH_LOOKUP: Arc<tokio::sync::Barrier>;
}

// Only the scoped matcher pauses. Inspection happens before the lookup
// starts, so it cannot race the production timeout or the fallback write.
pub(super) async fn before_match_lookup() {
    if let Ok(barrier) = MATCH_LOOKUP.try_with(Arc::clone) {
        barrier.wait().await;
        barrier.wait().await;
    }
}

tokio::task_local! {
    static AFTER_LOOKUP: Arc<tokio::sync::Barrier>;
    static BEFORE_DISPATCH: Arc<tokio::sync::Barrier>;
}

pub(super) async fn after_lookup() {
    if let Ok(barrier) = AFTER_LOOKUP.try_with(Arc::clone) {
        barrier.wait().await;
        barrier.wait().await;
    }
}

pub(super) async fn before_dispatch() {
    if let Ok(barrier) = BEFORE_DISPATCH.try_with(Arc::clone) {
        barrier.wait().await;
        barrier.wait().await;
    }
}

async fn revoked_during_mute_lookup(fail: bool) {
    let room = Room::new().await;
    room.assert_private_database().await;
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    let claim = room.queued_wake(&event, room.open);
    room.insert_claim(&claim).await;
    let state = &room.state;
    let wake = revalidated(state, &claim, WakeCheck::Inspect)
        .await
        .unwrap();
    assert!(wake_authorized(state, &wake).await.unwrap());
    let pool = state.db.pool();
    if fail {
        sqlx::query("ALTER TABLE personal_read_frontiers RENAME TO unavailable_frontiers")
            .execute(pool)
            .await
            .unwrap();
    }
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let removal = async {
        barrier.wait().await;
        state
            .db
            .remove_member(
                Scope::Channel(room.community, room.open),
                &wake.author,
                &room.sender.public_key().to_bytes(),
            )
            .await
            .unwrap();
        barrier.wait().await;
    };
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut budget = Duration::from_secs(30);
    let check = WakeCheck::Mutes(tokio::time::Instant::now() + budget);
    let worker = AFTER_LOOKUP.scope(
        barrier.clone(),
        finish_delivery_checks(state, &wake, check, &mut budget),
    );
    let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(worker, removal)
    })
    .await
    .unwrap();
    let lookup_failed = snapshotter
        .snapshot()
        .into_vec()
        .iter()
        .any(|(key, _, _, value)| {
            key.key().name() == "buzz_push_read_state_errors_total"
                && matches!(value, metrics_util::debugging::DebugValue::Counter(1))
        });
    assert_eq!(lookup_failed, fail, "exercise both mute lookup outcomes");
    assert!(result.is_none());
    let status: String =
        sqlx::query_scalar("SELECT state FROM push_wake_outbox WHERE community_id=$1 AND id=$2")
            .bind(room.community.as_uuid())
            .bind(wake.id)
            .fetch_one(state.db.pool())
            .await
            .unwrap();
    assert_eq!(status, "failed");
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn mute_outage_does_not_rematch_a_renewed_legacy_installation() {
    use buzz_db::push::{self, ActiveLease, LeaseVersion, ReplaceLeaseOutcome};
    let room = Room::new().await;
    room.assert_private_database().await;
    let mut state = (*room.state).clone();
    Arc::make_mut(&mut state.config).push_v1_mutes_enabled = true;
    let pool = state.db.pool();
    let author = room.reader.public_key().to_bytes();
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    let batch = room.batch(&[&event]).await;
    sqlx::query("INSERT INTO push_match_queue (community_id,event_id,state,claim_id,lease_until)
        VALUES ($1,$2,'matching',$3,now()+interval '1 minute')
        ON CONFLICT (community_id,event_id) DO UPDATE SET state='matching',claim_id=$3,lease_until=EXCLUDED.lease_until")
        .bind(room.community.as_uuid()).bind(event.id.as_bytes().as_slice()).bind(batch.claim_id)
        .execute(pool).await.unwrap();
    let subscriptions =
        serde_json::json!([{"filter":{"kinds":[9],"#h":[room.open]},"class":"default"}]);
    let renew = |generation, hash: &'static [u8; 32], grant: &'static str| {
        push::replace_active_lease(
            pool,
            room.community,
            &author,
            "legacy",
            LeaseVersion {
                source_event_id: hash,
                source_created_at: generation,
                generation,
                expires_at: i64::MAX / 2,
            },
            ActiveLease {
                endpoint_hash: hash,
                endpoint_grant: grant,
                max_class: "default",
                subscriptions: &subscriptions,
                skip_aware: false,
            },
        )
    };
    assert_eq!(
        renew(1, &[51; 32], "old").await.unwrap(),
        ReplaceLeaseOutcome::Accepted
    );
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE personal_read_frontiers IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let verify_ready = async {
        barrier.wait().await;
        let ready: Vec<String> = sqlx::query_scalar(
            "SELECT installation_id FROM push_wake_outbox WHERE community_id=$1 AND event_id=$2",
        )
        .bind(room.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(ready, ["legacy"]);
        barrier.wait().await;
    };
    let worker = MATCH_LOOKUP.scope(
        barrier.clone(),
        process_match_batch(&state, batch, Utc::now() + TimeDelta::seconds(30)),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(worker, verify_ready)
    })
    .await
    .expect("a stalled mute lookup must not hold the legacy wake");
    lock.rollback().await.unwrap();
    let claims =
        push::claim_due_wakes(pool, room.community, 10, Utc::now() + TimeDelta::minutes(1))
            .await
            .unwrap();
    let legacy = claims
        .iter()
        .find(|wake| wake.installation_id == "legacy")
        .unwrap();
    assert!(
        push::complete_wake(pool, room.community, legacy.id, legacy.claim_id)
            .await
            .unwrap()
    );
    assert_eq!(
        renew(2, &[52; 32], "new").await.unwrap(),
        ReplaceLeaseOutcome::Accepted
    );
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM push_match_queue WHERE community_id=$1 AND event_id=$2",
    )
    .bind(room.community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(remaining, 0, "no rematch under the new grant");
    assert_eq!(
        claims.len(),
        2,
        "the opted-in phone still gets a send-time mute check"
    );
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn gateway_not_found_only_counts_as_a_replay_after_recovery() {
    let room = Room::new().await;
    let mut state = (*room.state).clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    Arc::make_mut(&mut state.config).push_gateway_delivery_url = Some(
        format!("http://{}/deliver", listener.local_addr().unwrap())
            .parse()
            .unwrap(),
    );
    // The gateway accepts the first request, but the worker loses its
    // completion fence before it can persist the acknowledgement.
    let pool = state.db.pool().clone();
    let community = *room.community.as_uuid();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = requests.clone();
    let app = axum::Router::new().route(
        "/deliver",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let pool = pool.clone();
            let log = log.clone();
            async move {
                let id: Uuid = serde_json::from_value(body["request_id"].clone()).unwrap();
                let count = {
                    let mut ids = log.lock().unwrap();
                    ids.push(id);
                    ids.len()
                };
                if count == 2 {
                    sqlx::query(
                        "UPDATE push_wake_outbox SET claim_id=$3 WHERE community_id=$1 AND id=$2",
                    )
                    .bind(community)
                    .bind(id)
                    .bind(Uuid::new_v4())
                    .execute(&pool)
                    .await
                    .unwrap();
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"status":"accepted"})),
                    )
                } else {
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        axum::Json(serde_json::Value::Null),
                    )
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    for (recover, expected) in [(false, "failed"), (true, "delivered")] {
        let event = room.message(room.open, None, recover);
        room.ingest(event.clone()).await;
        let mut wake = room.queued_wake(&event, room.open);
        room.insert_claim(&wake).await;
        if recover {
            deliver_one(&state, &http, wake.clone(), &mut Duration::from_millis(250)).await;
        }
        {
            sqlx::query("UPDATE push_wake_outbox SET lease_until=now()-interval '1 second' WHERE community_id=$1 AND id=$2")
                .bind(room.community.as_uuid()).bind(wake.id).execute(state.db.pool()).await.unwrap();
            let id = wake.id;
            wake = state
                .db
                .claim_due_push_wakes(
                    Scope::Community(room.community),
                    1,
                    chrono::Utc::now() + chrono::TimeDelta::seconds(60),
                )
                .await
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(wake.id, id);
            assert_eq!(wake.attempt, 1);
            // A rolling downgrade reads only attempts + 1. A recovered
            // dispatch skips the first-attempt histogram and accepts replay 404.
            let (legacy_attempt, unconfirmed): (i32, i32) = sqlx::query_as(
                "SELECT attempts+1, unconfirmed_dispatches FROM push_wake_outbox WHERE community_id=$1 AND id=$2",
            ).bind(community).bind(id).fetch_one(state.db.pool()).await.unwrap();
            assert_eq!(legacy_attempt, if recover { 2 } else { 1 });
            assert_eq!(unconfirmed, i32::from(recover));
        }
        let id = wake.id;
        deliver_one(&state, &http, wake, &mut Duration::from_millis(250)).await;
        let status: String = sqlx::query_scalar(
            "SELECT state FROM push_wake_outbox WHERE community_id=$1 AND id=$2",
        )
        .bind(room.community.as_uuid())
        .bind(id)
        .fetch_one(state.db.pool())
        .await
        .unwrap();
        assert_eq!(status, expected);
    }
    let ids = requests.lock().unwrap();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[1], ids[2]);
    assert_ne!(ids[0], ids[1]);
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn failed_enqueue_does_not_duplicate_legacy_wake() {
    retry_after_partial_enqueue("legacy", "phone").await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn failed_enqueue_does_not_duplicate_opted_in_wake() {
    retry_after_partial_enqueue("phone", "legacy").await;
}

async fn retry_after_partial_enqueue(delivered: &'static str, failed: &'static str) {
    use buzz_db::push::{self, ActiveLease, LeaseVersion, ReplaceLeaseOutcome};
    let room = Room::new().await;
    room.assert_private_database().await;
    let mut state = (*room.state).clone();
    Arc::make_mut(&mut state.config).push_v1_mutes_enabled = true;
    let pool = state.db.pool();
    let author = room.reader.public_key().to_bytes();
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    let batch = room.batch(&[&event]).await;
    sqlx::query("INSERT INTO push_match_queue (community_id,event_id,state,claim_id,lease_until)
        VALUES ($1,$2,'matching',$3,now()-interval '1 second')
        ON CONFLICT (community_id,event_id) DO UPDATE SET state='matching',claim_id=$3,lease_until=EXCLUDED.lease_until")
        .bind(room.community.as_uuid()).bind(event.id.as_bytes().as_slice()).bind(batch.claim_id)
        .execute(pool).await.unwrap();
    let subscriptions =
        serde_json::json!([{"filter":{"kinds":[9],"#h":[room.open]},"class":"default"}]);
    let renew =
        |installation: &'static str, generation, hash: &'static [u8; 32], grant: &'static str| {
            push::replace_active_lease(
                pool,
                room.community,
                &author,
                installation,
                LeaseVersion {
                    source_event_id: hash,
                    source_created_at: 10 + generation,
                    generation,
                    expires_at: i64::MAX / 2,
                },
                ActiveLease {
                    endpoint_hash: hash,
                    endpoint_grant: grant,
                    max_class: "default",
                    subscriptions: &subscriptions,
                    skip_aware: installation == "phone",
                },
            )
        };
    assert_eq!(
        renew("legacy", 1, &[51; 32], "old").await.unwrap(),
        ReplaceLeaseOutcome::Accepted
    );

    sqlx::query(match failed {
        "phone" => "ALTER TABLE push_wake_outbox ADD CONSTRAINT fail_one CHECK (installation_id <> 'phone') NOT VALID",
        "legacy" => "ALTER TABLE push_wake_outbox ADD CONSTRAINT fail_one CHECK (installation_id <> 'legacy') NOT VALID",
        _ => unreachable!(),
    }).execute(pool).await.unwrap();
    process_match_batch(&state, batch, Utc::now() + TimeDelta::seconds(30)).await;
    sqlx::query("ALTER TABLE push_wake_outbox DROP CONSTRAINT fail_one")
        .execute(pool)
        .await
        .unwrap();
    let claims =
        push::claim_due_wakes(pool, room.community, 10, Utc::now() + TimeDelta::minutes(1))
            .await
            .unwrap();
    let sent = claims
        .iter()
        .find(|wake| wake.installation_id == delivered)
        .unwrap();
    assert!(
        push::complete_wake(pool, room.community, sent.id, sent.claim_id)
            .await
            .unwrap()
    );
    assert_eq!(
        renew(delivered, 2, &[52; 32], "new").await.unwrap(),
        ReplaceLeaseOutcome::Accepted
    );

    assert_eq!(
        renew("late", 1, &[53; 32], "late").await.unwrap(),
        ReplaceLeaseOutcome::Accepted
    );
    sqlx::query("UPDATE push_match_queue SET next_attempt_at=now() WHERE community_id=$1 AND event_id=$2 AND state='pending'")
        .bind(room.community.as_uuid()).bind(event.id.as_bytes().as_slice()).execute(pool).await.unwrap();
    let retry = push::claim_due_match_batch(pool, 1, Utc::now() + TimeDelta::minutes(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retry.retry_targets.len(), 1);
    process_match_batch(&state, retry, Utc::now() + TimeDelta::seconds(30)).await;
    let ids: Vec<String> =
        push::claim_due_wakes(pool, room.community, 10, Utc::now() + TimeDelta::minutes(1))
            .await
            .unwrap()
            .into_iter()
            .map(|w| w.installation_id)
            .collect();
    assert_eq!(ids, [failed]);
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn auth_recovery_preserves_legacy_wake() {
    use buzz_db::push;
    let room = Room::with_lease_capability(false).await;
    let pool = room.state.db.pool();
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    let mut wake = room.queued_wake(&event, room.open);
    room.insert_claim(&wake).await;
    for attempt in 1..=8 {
        assert!(push::retry_wake(
            pool,
            room.community,
            wake.id,
            wake.claim_id,
            Utc::now() - TimeDelta::seconds(1),
            push::WakeRetry::Deferred
        )
        .await
        .unwrap());
        wake = push::claim_due_wakes(pool, room.community, 1, Utc::now() + TimeDelta::minutes(1))
            .await
            .unwrap()
            .pop()
            .unwrap_or_else(|| panic!("lost wake after {attempt} deferrals"));
        assert_eq!(wake.attempt, 1);
    }
    assert!(
        prepare_delivery(&room.state, &wake, &mut Duration::from_millis(250))
            .await
            .is_some()
    );
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn revocation_before_dispatch_prevents_transport() {
    use buzz_db::push;
    let room = Room::with_lease_capability(false).await;
    room.assert_private_database().await;
    let mut state = (*room.state).clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    Arc::make_mut(&mut state.config).push_gateway_delivery_url = Some(
        format!("http://{}/deliver", listener.local_addr().unwrap())
            .parse()
            .unwrap(),
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = axum::Router::new().route(
        "/deliver",
        axum::routing::post(move || async move {
            tx.send(()).unwrap();
            axum::Json(serde_json::json!({"status":"accepted"}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    let wake = room.queued_wake(&event, room.open);
    room.insert_claim(&wake).await;
    let pool = state.db.pool();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let wake_id = wake.id;
    let revoke = async {
        barrier.wait().await;
        assert_eq!(
            push::revoke_lease(
                pool,
                room.community,
                &room.reader.public_key().to_bytes(),
                "phone",
                push::LeaseVersion {
                    source_event_id: &[2; 32],
                    source_created_at: 11,
                    generation: 2,
                    expires_at: i64::MAX / 2
                }
            )
            .await
            .unwrap(),
            push::ReplaceLeaseOutcome::Accepted
        );
        barrier.wait().await;
    };
    let http = reqwest::Client::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut budget = Duration::from_millis(250);
        tokio::join!(
            BEFORE_DISPATCH.scope(
                barrier.clone(),
                deliver_one(&state, &http, wake, &mut budget)
            ),
            revoke
        )
    })
    .await
    .unwrap();
    server.abort();
    assert!(rx.try_recv().is_err(), "transport used the revoked grant");
    let status: String =
        sqlx::query_scalar("SELECT state FROM push_wake_outbox WHERE community_id=$1 AND id=$2")
            .bind(room.community.as_uuid())
            .bind(wake_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn blocked_lookup_releases_the_only_writer() {
    blocked_delivery_batch(1, 1).await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn legacy_last_has_one_lookup_budget() {
    blocked_delivery_batch(15, 20).await;
}

async fn blocked_delivery_batch(opted_in: usize, connections: u32) {
    let room = Room::new().await;
    room.assert_private_database().await;
    let pool = room.state.db.pool();
    let mut state = (*room.state).clone();
    Arc::make_mut(&mut state.config).push_v1_mutes_enabled = true;
    let writer = sqlx::postgres::PgPoolOptions::new()
        .max_connections(connections)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    state.db = buzz_db::Db::from_pool(writer.clone());
    let mut wakes = Vec::new();
    for _ in 0..opted_in {
        let event = room.message(room.open, None, false);
        room.ingest(event.clone()).await;
        let wake = room.queued_wake(&event, room.open);
        room.insert_claim(&wake).await;
        wakes.push(wake);
    }
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    let mut legacy = room.queued_wake(&event, room.open);
    legacy.installation_id = "legacy".into();
    legacy.skip_aware = false;
    sqlx::query("INSERT INTO push_leases (community_id,author,installation_id,source_event_id,source_created_at,generation,active,endpoint_hash,endpoint_grant,max_class,subscriptions,expires_at)
        SELECT community_id,author,'legacy',$2,source_created_at,generation,true,$3,endpoint_grant,max_class,subscriptions,expires_at FROM push_leases WHERE community_id=$1 AND installation_id='phone'")
        .bind(room.community.as_uuid()).bind(&[51u8;32][..]).bind(&[52u8;32][..]).execute(pool).await.unwrap();
    room.insert_claim(&legacy).await;
    sqlx::query("UPDATE push_wake_outbox SET installation_id='legacy',endpoint_hash=$3 WHERE community_id=$1 AND id=$2")
        .bind(room.community.as_uuid()).bind(legacy.id).bind(&[52u8;32][..]).execute(pool).await.unwrap();
    wakes.push(legacy);
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE personal_read_frontiers IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let start = std::time::Instant::now();
    let batch = async {
        let mut budget = Duration::from_millis(250);
        for wake in &wakes {
            assert!(prepare_delivery(&state, wake, &mut budget).await.is_some());
        }
        sqlx::query("SELECT 1").execute(&writer).await.unwrap();
    };
    let result = tokio::time::timeout(Duration::from_secs(6), batch).await;
    assert!(
        snapshotter
            .snapshot()
            .into_vec()
            .iter()
            .any(|(key, _, _, value)| {
                key.key().name() == "buzz_push_read_state_errors_total"
                    && matches!(value, metrics_util::debugging::DebugValue::Counter(n) if *n > 0)
            }),
        "the blocked lookup should use the fallback"
    );
    let elapsed = start.elapsed();
    eprintln!("optional reads {opted_in}, elapsed {elapsed:?}");
    lock.rollback().await.unwrap();
    writer.close().await;
    assert!(
        result.is_ok() && elapsed < Duration::from_secs(2),
        "{opted_in} optional reads before legacy took {elapsed:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn mixed_workers_count_one_legacy_retry() {
    mixed_worker_retries(6, 1, 0).await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn mixed_workers_count_six_legacy_retries() {
    mixed_worker_retries(1, 6, 0).await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn mixed_workers_preserve_backoff_after_legacy_retry() {
    mixed_worker_retries(1, 1, 0).await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn legacy_access_deferrals_still_allow_a_first_send() {
    mixed_worker_retries(0, 0, MAX_ATTEMPTS).await;
}

async fn mixed_worker_retries(new_first: i32, old_count: i32, deferred: i32) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let room = Room::with_lease_capability(false).await;
    let mut state = (*room.state).clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Arc::make_mut(&mut state.config);
    config.push_v1_mutes_enabled = false;
    config.push_skip_agents_only_enabled = false;
    config.push_lease_v2_advertised = false;
    let url = format!("http://{}/deliver", listener.local_addr().unwrap())
        .parse::<url::Url>()
        .unwrap();
    config.push_gateway_delivery_url = Some(url.clone());
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let app = axum::Router::new().route(
        "/deliver",
        axum::routing::post(move || async move {
            counter.fetch_add(1, Ordering::Relaxed);
            if deferred > 0 {
                (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({"status":"accepted"})),
                )
            } else {
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(serde_json::Value::Null),
                )
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    let initial = room.queued_wake(&event, room.open);
    room.insert_claim(&initial).await;
    let pool = state.db.pool();
    let tenant = room.community.as_uuid();
    let id = initial.id;
    let claim = || {
        buzz_db::push::claim_due_wakes(pool, room.community, 1, Utc::now() + TimeDelta::minutes(1))
    };
    if deferred > 0 {
        // An old access deferral left exactly the same row as an old 503.
        sqlx::query(
            "UPDATE push_wake_outbox SET state='pending', attempts=$3, claim_id=NULL,
            lease_until=NULL, next_attempt_at=now() WHERE community_id=$1 AND id=$2",
        )
        .bind(tenant)
        .bind(id)
        .bind(deferred)
        .execute(pool)
        .await
        .unwrap();
        let wake = claim().await.unwrap().pop().unwrap();
        deliver_one(&state, &http, wake, &mut Duration::from_millis(250)).await;
        let status: String = sqlx::query_scalar(
            "SELECT state FROM push_wake_outbox WHERE community_id=$1 AND id=$2",
        )
        .bind(tenant)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(status, "delivered");
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
        return;
    }
    for n in 1..=MAX_ATTEMPTS {
        let start = Utc::now();
        if n > new_first && n <= new_first + old_count {
            // Legacy worker's claim and retry mutations for the only due row.
            let token = Uuid::new_v4();
            let attempt:i32 = sqlx::query_scalar("UPDATE push_wake_outbox SET state='sending', claim_id=$3,
                lease_until=now()+interval '1 minute', attempts=attempts+1
                WHERE community_id=$1 AND id=$2 AND state='pending' AND next_attempt_at<=now() RETURNING attempts")
                .bind(tenant).bind(id).bind(token).fetch_one(pool).await.unwrap();
            assert_eq!(attempt, n);
            let body = delivery_body(&initial.endpoint_grant, id, initial.expires_at).unwrap();
            let auth = nip98_header(&state.relay_keypair, url.as_str(), &body).unwrap();
            assert_eq!(
                send_gateway_request(&http, &url, body, auth)
                    .await
                    .unwrap()
                    .status(),
                reqwest::StatusCode::SERVICE_UNAVAILABLE
            );
            sqlx::query("UPDATE push_wake_outbox SET state='pending', next_attempt_at=$4, claim_id=NULL, lease_until=NULL
                WHERE community_id=$1 AND id=$2 AND claim_id=$3 AND state='sending'")
                .bind(tenant).bind(id).bind(token).bind(Utc::now()+TimeDelta::seconds(2_i64 << (attempt-1)))
                .execute(pool).await.unwrap();
        } else {
            let wake = if n == 1 {
                initial.clone()
            } else {
                claim().await.unwrap().pop().unwrap()
            };
            deliver_one(&state, &http, wake, &mut Duration::from_millis(250)).await;
        }
        let (status, due): (String, chrono::DateTime<Utc>) = sqlx::query_as(
            "SELECT state,next_attempt_at FROM push_wake_outbox WHERE community_id=$1 AND id=$2",
        )
        .bind(tenant)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(requests.load(Ordering::Relaxed), n as usize);
        if n == MAX_ATTEMPTS {
            assert_eq!(
                status, "failed",
                "the eighth counted attempt must exhaust the wake"
            );
        } else {
            assert_eq!(status, "pending");
            let delay = TimeDelta::seconds(2_i64 << (n - 1));
            assert!(
                (start + delay..=Utc::now() + delay).contains(&due),
                "wrong backoff after request {n}"
            );
        }
        sqlx::query(
            "UPDATE push_wake_outbox SET next_attempt_at=now() WHERE community_id=$1 AND id=$2",
        )
        .bind(tenant)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }
    assert!(claim().await.unwrap().is_empty());
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn shutdown_after_ready_enqueue_does_not_replay_a_completed_message() {
    use buzz_db::push;
    let room = Room::new().await;
    room.assert_private_database().await;
    let mut state = (*room.state).clone();
    Arc::make_mut(&mut state.config).push_v1_mutes_enabled = true;
    let pool = state.db.pool();
    let ready = room.message(room.open, None, true);
    let waiting = room.message(room.open, None, false);
    for event in [&ready, &waiting] {
        room.ingest(event.clone()).await;
        sqlx::query(
            "INSERT INTO push_match_queue (community_id,event_id) VALUES ($1,$2)
            ON CONFLICT (community_id,event_id) DO NOTHING",
        )
        .bind(room.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .execute(pool)
        .await
        .unwrap();
    }
    let until = || Utc::now() + TimeDelta::minutes(1);
    let batch = push::claim_due_match_batch(pool, 2, until())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(batch.jobs.len(), 2);
    let claim = batch.claim_id;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut worker =
        Box::pin(MATCH_LOOKUP.scope(barrier.clone(), process_match_batch(&state, batch, until())));
    tokio::select! {
        _ = &mut worker => panic!("matcher finished before the blocked lookup"),
        result = tokio::time::timeout(Duration::from_secs(5), barrier.wait()) => { result.unwrap(); }
    }
    // Suspend the matcher while the delivery worker completes the mention.
    let sent = push::claim_due_wakes(pool, room.community, 1, until())
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(sent.event_id, ready.id.as_bytes().as_slice());
    assert!(
        push::complete_wake(pool, room.community, sent.id, sent.claim_id)
            .await
            .unwrap()
    );
    drop(worker);
    let subscriptions =
        serde_json::json!([{"filter":{"kinds":[9],"#h":[room.open]},"class":"default"}]);
    assert_eq!(
        push::replace_active_lease(
            pool,
            room.community,
            &room.reader.public_key().to_bytes(),
            "phone",
            push::LeaseVersion {
                source_event_id: &[2; 32],
                source_created_at: 11,
                generation: 2,
                expires_at: i64::MAX / 2
            },
            push::ActiveLease {
                endpoint_hash: &[52; 32],
                endpoint_grant: "renewed",
                max_class: "default",
                subscriptions: &subscriptions,
                skip_aware: false
            }
        )
        .await
        .unwrap(),
        push::ReplaceLeaseOutcome::Accepted
    );
    sqlx::query("UPDATE push_match_queue SET lease_until=now()-interval '1 second' WHERE community_id=$1 AND claim_id=$2")
        .bind(room.community.as_uuid()).bind(claim).execute(pool).await.unwrap();
    let retry = push::claim_due_match_batch(pool, 2, until())
        .await
        .unwrap()
        .unwrap();
    process_match_batch(&state, retry, until()).await;
    let ids: Vec<_> = push::claim_due_wakes(pool, room.community, 10, until())
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.event_id)
        .collect();
    assert_eq!(ids, [waiting.id.as_bytes().to_vec()]);
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn expired_match_claim_keeps_the_last_legacy_attempt() {
    use buzz_db::push;
    let room = Room::with_lease_capability(false).await;
    room.assert_private_database().await;
    let mut state = (*room.state).clone();
    let config = Arc::make_mut(&mut state.config);
    config.push_v1_mutes_enabled = false;
    config.push_skip_agents_only_enabled = false;
    let pool = state.db.pool();
    let last = EventBuilder::new(Kind::Custom(9), "future")
        .tag(Tag::parse(["h", &room.open.to_string()]).unwrap())
        .custom_created_at(nostr::Timestamp::from(
            (Utc::now().timestamp() + 600) as u64,
        ))
        .sign_with_keys(&room.sender)
        .unwrap();
    let stale = room.message(room.open, None, false);
    for (event, attempts) in [(&last, 7_i32), (&stale, 6)] {
        room.ingest(event.clone()).await;
        sqlx::query(
            "INSERT INTO push_match_queue (community_id,event_id,attempts) VALUES ($1,$2,$3)
            ON CONFLICT (community_id,event_id) DO UPDATE SET attempts=EXCLUDED.attempts",
        )
        .bind(room.community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(attempts)
        .execute(pool)
        .await
        .unwrap();
    }
    let until = || Utc::now() + TimeDelta::minutes(1);
    // Pass an elapsed ordinary deadline so the real sweeper can run immediately.
    let batch = push::claim_due_match_batch(pool, 2, Utc::now() - TimeDelta::seconds(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(batch.jobs.len(), 2);
    assert_eq!(push::reap_exhausted_matches(pool).await.unwrap(), 0);
    let deadline: chrono::DateTime<Utc> = sqlx::query_scalar(
        "SELECT lease_until FROM push_match_queue WHERE community_id=$1 AND event_id=$2",
    )
    .bind(room.community.as_uuid())
    .bind(last.id.as_bytes().as_slice())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        deadline.timestamp(),
        last.created_at.as_secs() as i64 + 3600
    );
    // Only the younger job can be reclaimed. Its successor must survive
    // both the old matcher's enqueue and the old matcher's settlement.
    let next = push::claim_due_match_batch(pool, 2, until())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.jobs.len(), 1);
    assert_eq!(next.jobs[0].event.event.id, stale.id);
    process_match_batch(&state, batch, Utc::now() - TimeDelta::seconds(1)).await;
    let remaining: Vec<(Vec<u8>, Uuid)> =
        sqlx::query_as("SELECT event_id, claim_id FROM push_match_queue WHERE community_id=$1")
            .bind(room.community.as_uuid())
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(remaining, [(stale.id.as_bytes().to_vec(), next.claim_id)]);
    let sent = push::claim_due_wakes(pool, room.community, 10, until())
        .await
        .unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].event_id, last.id.as_bytes().as_slice());
    // The successor crashes on its last attempt. Once protection ends
    // even the old sweep predicate must be able to release retention.
    assert_eq!(push::reap_exhausted_matches(pool).await.unwrap(), 0);
    sqlx::query("UPDATE push_match_queue SET lease_until=now()-interval '1 second' WHERE community_id=$1 AND claim_id=$2")
        .bind(room.community.as_uuid()).bind(next.claim_id).execute(pool).await.unwrap();
    assert_eq!(push::reap_exhausted_matches(pool).await.unwrap(), 1);
    // Even if a late worker resumes with its old in-memory batch, a
    // missing row must never confer permission to enqueue.
    process_match_batch(&state, next, until()).await;
    assert!(push::claim_due_wakes(pool, room.community, 10, until())
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn explicit_content_purge_keeps_the_ordinary_final_match_deadline() {
    use buzz_db::{
        push,
        user_deletion::{content_batches::ContentBatchOptions, ExecutionMode},
    };
    use nostr::ToBech32;
    let room = Room::with_lease_capability(false).await;
    room.assert_private_database().await;
    let pool = room.state.db.pool();
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    sqlx::query(
        "INSERT INTO push_match_queue (community_id,event_id,attempts) VALUES ($1,$2,7)
        ON CONFLICT (community_id,event_id) DO UPDATE SET attempts=7",
    )
    .bind(room.community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .execute(pool)
    .await
    .unwrap();
    let ordinary = Utc::now() + TimeDelta::seconds(30);
    let batch = push::claim_due_match_batch(pool, 1, ordinary)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(batch.jobs[0].event.event.id, event.id);
    let options = ContentBatchOptions {
        community: *room.community.as_uuid(),
        pubkey: room.sender.public_key().to_bech32().unwrap(),
        relay_pubkey: Some(Keys::generate().public_key().to_hex()),
        batch_size: 100,
        max_items: 1000,
    };
    let store = room.state.db.user_deletion_store();
    // New claims carry the ordinary deadline. A legacy worker leaves it
    // null and requires the same protection via its original lease.
    let hold: chrono::DateTime<Utc> = sqlx::query_scalar(
        "SELECT content_hold_until FROM push_match_queue WHERE community_id=$1 AND claim_id=$2",
    )
    .bind(room.community.as_uuid())
    .bind(batch.claim_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(hold.timestamp_micros(), ordinary.timestamp_micros());
    for deadline in [Some(hold), None] {
        sqlx::query("UPDATE push_match_queue SET content_hold_until=$3 WHERE community_id=$1 AND claim_id=$2")
            .bind(room.community.as_uuid()).bind(batch.claim_id).bind(deadline).execute(pool).await.unwrap();
        let error = store
            .run_message_batches(&options, ExecutionMode::Delete, None, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("active-work"), "{error}");
    }
    // Simulate the ordinary deadline passing while the final matcher is stalled.
    sqlx::query("UPDATE push_match_queue SET content_hold_until=now()-interval '1 second' WHERE community_id=$1 AND claim_id=$2")
        .bind(room.community.as_uuid()).bind(batch.claim_id).execute(pool).await.unwrap();
    assert_eq!(push::reap_exhausted_matches(pool).await.unwrap(), 0);
    store
        .run_message_batches(&options, ExecutionMode::Delete, None, &mut Vec::new())
        .await
        .unwrap();
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM push_match_queue WHERE community_id=$1 AND event_id=$2",
    )
    .bind(room.community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(remaining, 0);
    process_match_batch(&room.state, batch, ordinary).await;
    assert!(push::claim_due_wakes(
        pool,
        room.community,
        10,
        Utc::now() + TimeDelta::seconds(30)
    )
    .await
    .unwrap()
    .is_empty());
}
