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
struct Room {
    state: Arc<crate::state::AppState>,
    community: CommunityId,
    tenant: TenantContext,
    reader: Keys,
    sender: Keys,
    muted: Uuid,
    open: Uuid,
}

impl Room {
    async fn new() -> Self {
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
            },
        )
        .await
        .expect("activate lease");
        assert_eq!(outcome, buzz_db::push::ReplaceLeaseOutcome::Accepted);
    }

    /// A kind-9 message in `channel`, replying to `root` when given, and
    /// tagging the reader with `p` when `tag_me`. Each has its own content, so
    /// two built in the same second never share an id.
    fn message(&self, channel: Uuid, root: Option<EventId>, tag_me: bool) -> nostr::Event {
        let content = Uuid::new_v4().to_string();
        let mut event = EventBuilder::new(Kind::Custom(9), content)
            .tag(Tag::parse(["h", &channel.to_string()]).unwrap());
        if let Some(root) = root {
            event = event.tag(Tag::parse(["e", &root.to_hex(), "", "reply"]).unwrap());
        }
        if tag_me {
            event = event.tag(Tag::parse(["p", &self.reader.public_key().to_hex()]).unwrap());
        }
        event.sign_with_keys(&self.sender).unwrap()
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
            .expect("apply intent");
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
            expires_at: i64::MAX / 2,
            queued_at: chrono::Utc::now(),
            attempt: 1,
        }
    }

    /// Whether the delivery worker's send-time check still lets `wake` out,
    /// with the flag set to `enabled`.
    async fn sends(&self, wake: &buzz_db::push::ClaimedWake, enabled: bool) -> bool {
        let mut state = (*self.state).clone();
        Arc::make_mut(&mut state.config).push_v1_mutes_enabled = enabled;
        wake_authorized(&state, wake).await.expect("revalidate")
    }

    /// Which jobs in `batch` wake the reader, through the matcher's own
    /// context load, with the flag set to `enabled`.
    async fn wakes(&self, batch: &buzz_db::push::ClaimedMatchBatch, enabled: bool) -> Vec<bool> {
        let mut state = (*self.state).clone();
        Arc::make_mut(&mut state.config).push_v1_mutes_enabled = enabled;
        let context = load_match_context(&state, batch)
            .await
            .expect("match context");
        batch
            .jobs
            .iter()
            .map(|job| !match_job(job, &context).expect("match").is_empty())
            .collect()
    }
}

fn target(channel: Uuid, root: Option<EventId>) -> ReadTarget {
    ReadTarget {
        channel_id: channel,
        root_id: root.map(|root| root.to_hex()),
    }
}

/// A lease author's `/buzz/v1` mutes and follows on real rows, through the
/// matcher's own context load. With `push_v1_mutes_enabled`, a message wakes
/// no one where the reader muted every scope it sits in: a muted channel's
/// top-level message, a reply in a muted or unfollowed thread. A message that
/// tags the reader still wakes them. A followed thread, a thread left in the
/// default state inside a muted channel, and an unmuted channel still wake.
/// With the flag off, every one of them wakes, as before.
/// Mutations: skip the mention exemption → RED (the tagged rows stop waking);
/// read only the channel row → RED (the unfollowed and muted thread replies
/// wake); let a channel mute silence its threads → RED (the default thread in
/// the muted channel stops waking); ignore the flag → RED (flag-off rows go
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

    let events: Vec<&nostr::Event> = cases.iter().map(|(_, event, _)| event).collect();
    let batch = room.batch(&events).await;
    for enabled in [true, false] {
        let woken: Vec<(&str, bool)> = cases
            .iter()
            .map(|(label, _, _)| *label)
            .zip(room.wakes(&batch, enabled).await)
            .collect();
        let expected: Vec<(&str, bool)> = cases
            .iter()
            .map(|(label, _, wakes)| (*label, *wakes || !enabled))
            .collect();
        assert_eq!(woken, expected, "push_v1_mutes_enabled={enabled}");
    }
}

/// A wake queued before the reader muted its scope is held back at send time:
/// mute state bumps no lease generation, so only this check sees it. A
/// mention still goes out, and with the flag off everything does.
/// Mutations: drop the send-time check → RED (the plain replies send); skip
/// its mention exemption → RED (the tagged reply is held back); skip its flag
/// check → RED (flag-off rows are held back).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn a_mute_after_matching_holds_back_queued_wakes_except_mentions() {
    let room = Room::new().await;
    let (muted, open) = (room.muted, room.open);
    let thread = room.root(open).await;
    let in_muted = room.root(muted).await;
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
        (
            "thread in muted channel",
            room.message(muted, Some(in_muted), false),
            muted,
            true,
        ),
    ];
    for (_, event, _, _) in &cases {
        room.ingest(event.clone()).await;
    }
    let wakes: Vec<_> = cases
        .iter()
        .map(|(_, event, channel, _)| room.queued_wake(event, *channel))
        .collect();
    room.mute(open, Some(thread)).await;
    room.mute(muted, None).await;

    for enabled in [true, false] {
        let mut sent = Vec::new();
        for ((label, _, _, _), wake) in cases.iter().zip(&wakes) {
            sent.push((*label, room.sends(wake, enabled).await));
        }
        let expected: Vec<(&str, bool)> = cases
            .iter()
            .map(|(label, _, _, sends)| (*label, *sends || !enabled))
            .collect();
        assert_eq!(sent, expected, "push_v1_mutes_enabled={enabled}");
    }
}
