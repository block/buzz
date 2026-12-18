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

    /// Queue a wake for the reader's lease for `event`, as the matcher does.
    async fn queue_wake(&self, event: &nostr::Event) {
        sqlx::query(
            "INSERT INTO push_wake_outbox (community_id, author, installation_id, \
                 lease_generation, endpoint_hash, event_id, class, expires_at) \
             VALUES ($1, $2, 'phone', 1, $3, $4, 'default', $5)",
        )
        .bind(self.community.as_uuid())
        .bind(self.reader.public_key().to_bytes().as_slice())
        .bind([42u8; 32].as_slice())
        .bind(event.id.as_bytes().as_slice())
        .bind(i64::MAX / 2)
        .execute(self.state.db.pool())
        .await
        .expect("queue wake");
    }

    /// The reader's due wakes, claimed until `until`.
    async fn claim(&self, until: chrono::DateTime<Utc>) -> Vec<buzz_db::push::ClaimedWake> {
        self.state
            .db
            .claim_due_push_wakes(Scope::Community(self.community), 10, until)
            .await
            .expect("claim")
    }

    /// The one wake [`Self::queue_wake`] queued for `event`, claimed for a
    /// minute.
    async fn queue_and_claim(&self, event: &nostr::Event) -> buzz_db::push::ClaimedWake {
        self.queue_wake(event).await;
        let mut claimed = self.claim(Utc::now() + TimeDelta::seconds(60)).await;
        assert_eq!(claimed.len(), 1, "one wake claimed");
        claimed.remove(0)
    }

    /// Wake `id`'s state in the outbox and how many claims it has had.
    async fn outbox_row(&self, id: Uuid) -> (String, i32) {
        sqlx::query_as(
            "SELECT state, attempts FROM push_wake_outbox WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(id)
        .fetch_one(self.state.db.pool())
        .await
        .expect("outbox row")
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
        let message = state
            .db
            .get_event_by_id(Scope::Community(self.community), &wake.event_id)
            .await
            .expect("load message")
            .expect("stored message")
            .event;
        let gate = wake_authorized(&state, wake, &message)
            .await
            .expect("revalidate");
        let Some(probe) = gate.read_state_probe(wake) else {
            return gate == SendGate::Send;
        };
        let read = state
            .db
            .push_read_state(
                Scope::Channels(self.community, vec![probe.channel_id]),
                std::slice::from_ref(&probe),
            )
            .await;
        !quiet_by_read_state(read, wake, &probe)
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
        let mut context = load_match_context(&state, batch)
            .await
            .expect("match context");
        match_batch(&state, batch, &mut context)
            .await
            .into_iter()
            .map(|matched| !matched.expect("match").wakes.is_empty())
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
        )
        .await
        .expect("read state");
    let awake: Vec<&[u8]> = read.awake.iter().map(|(_, _, root)| &root[..]).collect();
    assert_eq!(awake, [inside.as_bytes().as_slice()], "only where muted");
    assert!(!read.muted.is_empty(), "the muted channel's rows are read");
    let fenced = room
        .state
        .db
        .push_read_state(Scope::Channels(room.community, vec![room.open]), &probes)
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
        .push_read_state(Scope::Channels(room.community, vec![muted]), &[probe])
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
/// them. Mutations: read every lease as skip-aware at match time → RED
/// (the older lease stops waking); read none as skip-aware → RED (the
/// skip-aware lease wakes); drop the send gate → RED (the older lease's
/// queued wake is held back).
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
        let sent = [
            room.sends(&room.queued_wake(&muted_message, muted), true)
                .await,
            room.sends(&room.queued_wake(&plain, open), true).await,
        ];
        assert_eq!(
            (room.wakes(&batch, true, true).await, sent),
            (vec![!skip_aware, !skip_aware, true], [!skip_aware, true],),
            "skip_aware={skip_aware}: matcher (muted, agents-only, plain), \
             then send (muted, plain)"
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
/// and the next claim takes it under the same id. Once its claims are used
/// up, an expired claim fails it, so a wake whose checks always outlast the
/// claim ends instead of being reclaimed until it expires. Mutations: fail
/// the wake on an expired claim → RED (the next claim finds nothing); never
/// fail it → RED (the last claim's wake stays in `sending`).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_wake_whose_claim_ran_out_is_left_for_the_next_claim() {
    let room = Room::new().await;
    let event = room.message(room.open, None, false);
    room.ingest(event.clone()).await;
    room.queue_wake(&event).await;
    let held = room.claim(Utc::now() - TimeDelta::seconds(1)).await;
    let ids: Vec<Uuid> = held.iter().map(|wake| wake.id).collect();
    for wake in held {
        deliver_one(&room.state, &reqwest::Client::new(), wake).await;
    }
    let next = room.claim(Utc::now() + TimeDelta::seconds(60)).await;
    let next: Vec<Uuid> = next.iter().map(|wake| wake.id).collect();
    assert_eq!(
        (ids.len(), next.clone()),
        (1, ids),
        "the next claim takes the same wake"
    );
    sqlx::query(
        "UPDATE push_wake_outbox SET attempts = $2 - 1, state = 'pending' WHERE community_id = $1",
    )
    .bind(room.community.as_uuid())
    .bind(MAX_ATTEMPTS)
    .execute(room.state.db.pool())
    .await
    .expect("use up all but one claim");
    let last = room.claim(Utc::now() - TimeDelta::seconds(1)).await;
    assert_eq!(last.len(), 1, "the last claim takes it");
    for wake in last {
        deliver_one(&room.state, &reqwest::Client::new(), wake).await;
    }
    assert_eq!(
        room.outbox_row(next[0]).await,
        ("failed".to_owned(), MAX_ATTEMPTS),
        "an expired last claim fails the wake"
    );
}

/// When the read-state lookup a send waits on fails, the wake goes out as if
/// nothing were muted, without spending a retry, but only once the final
/// check's lease, wake and claim checks pass: a wake whose lease was revoked
/// after it was claimed still fails. With the lookup working, a muted
/// channel's wake is held back at the final check.
/// Mutations: hold the wake back on a failed lookup → RED (it fails); retry
/// it → RED (it goes back to pending); skip the final revalidation on a
/// failed lookup → RED (the revoked lease's wake passes); skip the read
/// state in the final check → RED (the muted wake goes out).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_failed_read_state_lookup_sends_only_wakes_every_other_check_lets_out() {
    let room = Room::new().await;
    let messages: [nostr::Event; 3] =
        std::array::from_fn(|_| room.message(room.muted, None, false));
    for event in &messages {
        room.ingest(event.clone()).await;
    }
    room.mute(room.muted, None).await;
    let mut state = (*room.state).clone();
    Arc::make_mut(&mut state.config).push_v1_mutes_enabled = true;
    let http = reqwest::Client::new();
    let mut found = Vec::new();
    for (index, event) in messages[..2].iter().enumerate() {
        if index == 1 {
            sqlx::query(
                "ALTER TABLE personal_read_frontiers RENAME TO personal_read_frontiers_gone",
            )
            .execute(room.state.db.pool())
            .await
            .expect("break the read-state lookup");
        }
        let wake = room.queue_and_claim(event).await;
        let id = wake.id;
        deliver_one(&state, &http, wake).await;
        found.push(room.outbox_row(id).await);
    }
    let wake = room.queue_and_claim(&messages[2]).await;
    let revoked = buzz_db::push::revoke_lease(
        room.state.db.pool(),
        room.community,
        &room.reader.public_key().to_bytes(),
        "phone",
        buzz_db::push::LeaseVersion {
            source_event_id: &[2; 32],
            source_created_at: 20,
            generation: 2,
            expires_at: i64::MAX / 2,
        },
    )
    .await
    .expect("revoke lease");
    assert_eq!(revoked, buzz_db::push::ReplaceLeaseOutcome::Accepted);
    let passed = final_check(&state, &wake, SendGate::ReadState)
        .await
        .is_some();
    found.push(room.outbox_row(wake.id).await);
    let row = |state: &str| (state.to_owned(), 1);
    assert_eq!(
        (found, passed),
        (vec![row("failed"), row("sending"), row("failed")], false),
        "(outbox state, claims): muted with the lookup working, muted with it \
         failing (reaches transport; no gateway here), then revoked after the claim"
    );
}
