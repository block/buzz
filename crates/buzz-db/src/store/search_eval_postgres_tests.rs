//! The search evaluation reads only live messages in listed public channels,
//! samples within its scan bound, and rechecks access as of now.

use super::search_eval::{SampleHolds, SampleStratum, SAMPLE_SCAN_ROWS};
use crate::channel::ChannelUpdate;
use crate::search::{AuthorKind, SearchStore};
use crate::{Db, Scope};
use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

const T0: i64 = 1_773_532_800; // 2026-03-15 UTC

struct Fixture {
    db: Db,
    store: SearchStore,
    pool: PgPool,
    community: CommunityId,
    person: Keys,
    agent: Keys,
    relay: Keys,
    listed: Uuid,
}

impl Fixture {
    async fn new() -> Self {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test DB");
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            crate::migration::run_migrations(&pool)
                .await
                .expect("migrate test DB");
        }
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
            .bind(community.as_uuid())
            .bind(format!("search-eval-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .expect("insert community");
        let (person, agent) = (Keys::generate(), Keys::generate());
        for (keys, owner) in [(&person, None), (&agent, Some(person.public_key()))] {
            sqlx::query(
                "INSERT INTO users(community_id,pubkey,agent_owner_pubkey) VALUES($1,$2,$3)",
            )
            .bind(community.as_uuid())
            .bind(keys.public_key().to_bytes().to_vec())
            .bind(owner.map(|key| key.to_bytes().to_vec()))
            .execute(&pool)
            .await
            .expect("insert user");
        }
        let mut fixture = Self {
            db: Db::from_pool(pool.clone()),
            store: SearchStore::from_pool(pool.clone()),
            pool,
            community,
            person,
            agent,
            relay: Keys::generate(),
            listed: Uuid::nil(),
        };
        fixture.listed = fixture
            .channel("listed", ChannelType::Stream, ChannelVisibility::Open)
            .await;
        fixture
    }

    async fn channel(&self, name: &str, kind: ChannelType, visibility: ChannelVisibility) -> Uuid {
        self.db
            .create_channel(
                Scope::Home(self.community),
                name,
                kind,
                visibility,
                None,
                &self.person.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id
    }

    async fn unlist(&self, channel: Uuid) {
        self.db
            .update_channel(
                Scope::Channel(self.community, channel),
                ChannelUpdate {
                    unlisted: Some(true),
                    ..Default::default()
                },
                &self.person.public_key().to_bytes(),
            )
            .await
            .expect("unlist");
    }

    async fn post(&self, keys: &Keys, channel: Uuid, text: &str, at: i64) -> ([u8; 32], i64) {
        self.event(keys, channel, 9, text, at, Vec::new()).await
    }

    async fn edit(&self, channel: Uuid, target: [u8; 32], text: &str, at: i64) -> [u8; 32] {
        let tag = Tag::parse(["e", &hex::encode(target)]).expect("e tag");
        let keys = self.person.clone();
        self.event(&keys, channel, 40003, text, at, vec![tag])
            .await
            .0
    }

    async fn event(
        &self,
        keys: &Keys,
        channel: Uuid,
        kind: u16,
        text: &str,
        at: i64,
        tags: Vec<Tag>,
    ) -> ([u8; 32], i64) {
        let event = EventBuilder::new(Kind::Custom(kind), text)
            .tags(tags)
            .custom_created_at(Timestamp::from(at as u64))
            .sign_with_keys(keys)
            .expect("sign");
        // Admission refuses messages this old; an evaluation reads them.
        sqlx::query(
            "INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,channel_id) \
             VALUES ($1,$2,$3,to_timestamp($4),$5,$6,$7,$8,$9)",
        )
        .bind(self.community.as_uuid())
        .bind(event.id.to_bytes().to_vec())
        .bind(event.pubkey.to_bytes().to_vec())
        .bind(at)
        .bind(i32::from(kind))
        .bind(serde_json::to_value(&event.tags).expect("tags"))
        .bind(text)
        .bind(event.sig.serialize().to_vec())
        .bind(channel)
        .execute(&self.pool)
        .await
        .expect("insert event");
        (event.id.to_bytes(), at)
    }

    async fn delete(&self, id: [u8; 32]) {
        sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(self.community.as_uuid())
            .bind(id.to_vec())
            .execute(&self.pool)
            .await
            .expect("delete");
    }

    async fn sample(&self, author: AuthorKind, holds: SampleHolds, offsets: &[i64]) -> Vec<String> {
        self.sample_without(author, holds, offsets, Vec::new())
            .await
    }

    async fn sample_without(
        &self,
        author: AuthorKind,
        holds: SampleHolds,
        offsets: &[i64],
        skip: Vec<[u8; 32]>,
    ) -> Vec<String> {
        let stratum = SampleStratum {
            since: T0 - 1_000_000,
            author,
            holds,
            skip,
        };
        let relay = self.relay.public_key().to_bytes();
        let keys = self
            .store
            .sample_messages(self.community, &stratum, offsets, relay)
            .await
            .expect("sample");
        let mut found = self
            .store
            .listed_messages(self.community, &keys, relay)
            .await
            .expect("read the sample");
        assert_eq!(found.len(), keys.len());
        assert!(found.iter().all(|m| m.author == author && !m.edited));
        found.sort_by_key(|message| message.created_at);
        found.into_iter().map(|message| message.text).collect()
    }

    /// The text and edited flag of each readable message, by text.
    async fn readable(&self, keys: &[([u8; 32], i64)]) -> Vec<(String, bool)> {
        let mut found: Vec<_> = self
            .store
            .listed_messages(self.community, keys, self.relay.public_key().to_bytes())
            .await
            .expect("recheck")
            .into_iter()
            .map(|message| (message.text, message.edited))
            .collect();
        found.sort();
        found
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn sample_holds_only_live_unedited_messages_in_listed_channels() {
    let fx = Fixture::new().await;
    let private = fx
        .channel("private", ChannelType::Stream, ChannelVisibility::Private)
        .await;
    let unlisted = fx
        .channel("unlisted", ChannelType::Stream, ChannelVisibility::Open)
        .await;
    fx.unlist(unlisted).await;
    let person = fx.person.clone();
    // Far apart, so each offset sees one message first.
    let gap = 1_000;
    let kept = fx.post(&person, fx.listed, "kept", T0).await;
    fx.post(&person, private, "in private", T0 + gap).await;
    fx.post(&person, unlisted, "in unlisted", T0 + 2 * gap)
        .await;
    let deleted = fx.post(&person, fx.listed, "deleted", T0 + 3 * gap).await;
    fx.delete(deleted.0).await;
    let edited = fx.post(&person, fx.listed, "edited", T0 + 4 * gap).await;
    fx.edit(fx.listed, edited.0, "new text", T0 + 4 * gap + 1)
        .await;
    fx.post(&person, fx.listed, &"x".repeat(17_000), T0 + 5 * gap)
        .await;

    let offsets: Vec<i64> = (0..7).map(|n| T0 + n * gap).collect();
    assert_eq!(
        fx.sample(AuthorKind::Person, SampleHolds::Any, &offsets)
            .await,
        ["kept"]
    );
    assert_eq!(fx.readable(&[kept]).await, [("kept".to_string(), false)]);
    assert_eq!(
        fx.store.listed_channel_ids(fx.community).await.unwrap(),
        [fx.listed]
    );
    assert_eq!(
        fx.store
            .oldest_searchable_message(fx.community)
            .await
            .unwrap(),
        Some(T0)
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn sample_splits_authors_and_text_and_takes_few_rows_per_offset() {
    let fx = Fixture::new().await;
    let (person, agent, relay) = (fx.person.clone(), fx.agent.clone(), fx.relay.clone());
    for (n, text) in ["plain one", "plain two", "plain three", "trưa menu"]
        .iter()
        .enumerate()
    {
        fx.post(&person, fx.listed, text, T0 + n as i64).await;
    }
    fx.post(&agent, fx.listed, "see https://example.org/docs", T0 + 10)
        .await;
    fx.post(&relay, fx.listed, "restarted servers", T0 + 11)
        .await;
    let at = [T0 + 100];

    // Two rows per offset, the newest first, however many fit.
    let mut newest = fx.sample(AuthorKind::Person, SampleHolds::Any, &at).await;
    newest.sort();
    assert_eq!(newest, ["plain three", "trưa menu"]);
    // The relay's own messages are an agent's.
    assert_eq!(
        fx.sample(AuthorKind::Agent, SampleHolds::Any, &at).await,
        ["see https://example.org/docs", "restarted servers"]
    );
    assert_eq!(
        fx.sample(AuthorKind::Person, SampleHolds::AccentedLetter, &at)
            .await,
        ["trưa menu"]
    );
    assert_eq!(
        fx.sample(AuthorKind::Agent, SampleHolds::Link, &at).await,
        ["see https://example.org/docs"]
    );
    let words = SampleHolds::AnyWord(vec!["policies".into(), "servers".into()]);
    assert_eq!(
        fx.sample(AuthorKind::Agent, words, &at).await,
        ["restarted servers"]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_skipped_message_leaves_its_place_to_an_older_one() {
    let fx = Fixture::new().await;
    let person = fx.person.clone();
    let mut ids = Vec::new();
    for (n, text) in ["one", "two", "three", "four"].iter().enumerate() {
        ids.push(fx.post(&person, fx.listed, text, T0 + n as i64).await.0);
    }
    let skip = vec![ids[3], ids[2]];
    assert_eq!(
        fx.sample_without(AuthorKind::Person, SampleHolds::Any, &[T0 + 100], skip)
            .await,
        ["one", "two"]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn sample_scans_a_bounded_number_of_rows() {
    let fx = Fixture::new().await;
    let person = fx.person.clone();
    fx.post(&person, fx.listed, "https://example.org/old", T0)
        .await;
    for n in 1..SAMPLE_SCAN_ROWS {
        fx.post(&person, fx.listed, "no link", T0 + n).await;
    }
    let at = [T0 + SAMPLE_SCAN_ROWS + 10];
    let links = || fx.sample(AuthorKind::Person, SampleHolds::Link, &at);
    assert_eq!(links().await.len(), 1, "the last row within the scan");
    fx.post(&person, fx.listed, "no link", T0 + SAMPLE_SCAN_ROWS)
        .await;
    assert!(links().await.is_empty(), "one row past the scan");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn access_and_text_are_rechecked_as_of_now() {
    let fx = Fixture::new().await;
    let other = fx
        .channel("other", ChannelType::Forum, ChannelVisibility::Open)
        .await;
    let person = fx.person.clone();
    let plain = fx.post(&person, fx.listed, "plain", T0).await;
    let edited = fx.post(&person, fx.listed, "first", T0 + 1).await;
    let elsewhere = fx.post(&person, other, "elsewhere", T0 + 2).await;
    let keys = [plain, edited, elsewhere, ([7; 32], T0)];
    let row = |text: &str, edited| (text.to_string(), edited);
    assert_eq!(
        fx.readable(&keys).await,
        [
            row("elsewhere", false),
            row("first", false),
            row("plain", false)
        ]
    );

    let second = fx.edit(fx.listed, edited.0, "second", T0 + 3).await;
    let latest = fx.edit(fx.listed, edited.0, "third", T0 + 4).await;
    fx.unlist(other).await;
    assert_eq!(
        fx.readable(&keys).await,
        [row("plain", false), row("third", true)]
    );

    fx.delete(latest).await;
    fx.delete(plain.0).await;
    assert_eq!(fx.readable(&keys).await, [row("second", true)]);

    // The index may still hold an edit deleted a moment ago, and holds the
    // message's own text again later.
    fx.delete(second).await;
    assert_eq!(fx.readable(&keys).await, [row("first", true)]);
    sqlx::query(
        "UPDATE events SET deleted_at = now() - interval '61 minutes' \
         WHERE community_id = $1 AND kind = 40003",
    )
    .bind(fx.community.as_uuid())
    .execute(&fx.pool)
    .await
    .expect("age the deletions");
    assert_eq!(fx.readable(&keys).await, [row("first", false)]);

    // Another community never reads these.
    let stranger = CommunityId::from_uuid(Uuid::new_v4());
    assert!(fx
        .store
        .listed_messages(stranger, &keys, [0; 32])
        .await
        .unwrap()
        .is_empty());
}
