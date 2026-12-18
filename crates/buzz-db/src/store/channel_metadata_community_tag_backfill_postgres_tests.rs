//! The `channel_metadata.community_tag.v1` backfill re-signs each live
//! channel's kind:39000 that lacks the `community` tag, through the production
//! store (`register`, `start`, `claim`, `run_batch`, `validate_and_complete`)
//! and the relay's own lock-and-replace writer, and leaves everything else
//! alone.

use std::sync::Arc;
use std::time::Duration;

use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;
use uuid::Uuid;

use super::backfill::{
    Audited, Backfill, BackfillStore, BatchOutcome, Checked, Claim, Control, ExecutionLimits,
    OperatorRequest, RetryPolicy, ValidationOutcome,
};
use super::channel_metadata_community_tag_backfill::ChannelMetadataCommunityTag;
use crate::{Db, Scope};

fn limits() -> ExecutionLimits {
    ExecutionLimits {
        lease: Duration::from_secs(120),
        batch_timeout: Duration::from_secs(30),
        lock_timeout: Duration::from_secs(5),
        validation_timeout: Duration::from_secs(30),
        retry: RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    }
}

struct Fixture {
    pool: PgPool,
    db: Db,
    store: BackfillStore,
    relay: Keys,
    _scratch: crate::test_support::ScratchDb,
}

async fn fixture() -> Fixture {
    let (pool, scratch) = crate::test_support::ScratchDb::migrated(
        &crate::test_support::database_url(),
        "channel_metadata_tag",
    )
    .await;
    let db = Db::from_pool(pool.clone());
    let store = db.backfill_store();
    Fixture {
        pool,
        db,
        store,
        relay: Keys::generate(),
        _scratch: scratch,
    }
}

fn op() -> OperatorRequest {
    OperatorRequest {
        request_id: Uuid::new_v4(),
        actor: [7; 32],
    }
}

fn fresh<T: std::fmt::Debug>(audited: Audited<T>) -> T {
    match audited {
        Audited::Fresh(outcome) => outcome,
        other => panic!("expected a fresh outcome, got {other:?}"),
    }
}

/// A community with a fixed first byte, so communities sort in the order the
/// test names them.
async fn community(pool: &PgPool, rank: u8) -> CommunityId {
    let mut bytes = *Uuid::new_v4().as_bytes();
    bytes[0] = rank;
    let id = Uuid::from_bytes(bytes);
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("tag-backfill-{}.example", id.simple()))
        .execute(pool)
        .await
        .expect("insert community");
    CommunityId::from_uuid(id)
}

async fn channel(pool: &PgPool, community: CommunityId, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO channels(community_id, id, name, visibility, channel_type, created_by, topic) \
         VALUES($1, $2, $3, 'open', 'stream', $4, 'a topic')",
    )
    .bind(community.as_uuid())
    .bind(id)
    .bind(name)
    .bind(Keys::generate().public_key().to_bytes().as_slice())
    .execute(pool)
    .await
    .expect("insert channel");
    id
}

/// Store a kind:39000 for `channel` signed by `signer`: the tags a new
/// publication has, without the `community` tag when `tagged` is false, which
/// is what releases before NIP-MA signed.
async fn publish(
    fixture: &Fixture,
    signer: &Keys,
    community: CommunityId,
    channel_id: Uuid,
    tagged: bool,
    content: &str,
) -> nostr::Event {
    let channel = crate::channel::get_channel(&fixture.pool, community, channel_id)
        .await
        .expect("channel");
    let tags: Vec<Tag> = crate::channel::group_metadata_tags(&channel, &[], true)
        .into_iter()
        .filter(|tag| tagged || tag.first().map(String::as_str) != Some("community"))
        .map(|tag| Tag::parse(tag).expect("tag"))
        .collect();
    let created_at = nostr::Timestamp::from(nostr::Timestamp::now().as_secs() - 100);
    let event = EventBuilder::new(Kind::Custom(39000), content)
        .tags(tags)
        .custom_created_at(created_at)
        .sign_with_keys(signer)
        .expect("sign");
    let (_, inserted) = fixture
        .db
        .replace_addressable_event(Scope::Channel(community, channel_id), &event)
        .await
        .expect("store metadata");
    assert!(inserted);
    event
}

/// One live row of a channel's kind:39000: id, tags, content, created_at.
#[derive(Debug, PartialEq)]
struct Live {
    id: Vec<u8>,
    tags: Vec<Vec<String>>,
    content: String,
    created_at: i64,
}

async fn live(pool: &PgPool, community: CommunityId, channel: Uuid) -> Live {
    let rows: Vec<(Vec<u8>, String, String, i64)> = sqlx::query_as(
        "SELECT id, tags::text, content, extract(epoch FROM created_at)::bigint FROM events \
         WHERE community_id = $1 AND kind = 39000 AND channel_id = $2 AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .fetch_all(pool)
    .await
    .expect("read live metadata");
    assert_eq!(rows.len(), 1, "exactly one live kind:39000 per channel");
    let (id, tags, content, created_at) = rows.into_iter().next().expect("one");
    Live {
        id,
        tags: serde_json::from_str(&tags).expect("tags"),
        content,
        created_at,
    }
}

fn community_tags(live: &Live) -> Vec<&Vec<String>> {
    live.tags
        .iter()
        .filter(|tag| tag.first().map(String::as_str) == Some("community"))
        .collect()
}

fn has_tag(live: &Live, community: CommunityId) -> bool {
    community_tags(live)
        .iter()
        .any(|tag| tag.get(1) == Some(&community.to_string()))
}

async fn untagged_total(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM events e WHERE e.kind = 39000 AND e.deleted_at IS NULL \
         AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) t(v) \
                         WHERE t.v ->> 0 = 'community' AND t.v ->> 1 = e.community_id::text)",
    )
    .fetch_one(pool)
    .await
    .expect("count untagged")
}

async fn started(fixture: &Fixture, definition: &ChannelMetadataCommunityTag) -> Claim {
    fixture
        .store
        .register(Backfill::id(definition), "test")
        .await
        .expect("register");
    let control = fresh(
        fixture
            .store
            .start(definition, &limits(), &op())
            .await
            .expect("start"),
    );
    assert!(matches!(control, Control::Applied(_)), "{control:?}");
    claim(fixture, definition).await
}

async fn claim(fixture: &Fixture, definition: &ChannelMetadataCommunityTag) -> Claim {
    fixture
        .store
        .claim(
            &[Backfill::id(definition).clone()],
            "worker",
            limits().lease,
        )
        .await
        .expect("claim")
        .expect("claimable")
}

async fn run_batches(
    fixture: &Fixture,
    definition: &ChannelMetadataCommunityTag,
    claim: &Claim,
) -> Vec<BatchOutcome> {
    let mut outcomes = Vec::new();
    loop {
        let outcome = fixture
            .store
            .run_batch(definition, claim, &limits())
            .await
            .expect("run a batch");
        outcomes.push(outcome);
        if !matches!(outcome, BatchOutcome::Advanced { .. }) {
            return outcomes;
        }
    }
}

async fn validate_is_violated(
    fixture: &Fixture,
    definition: &ChannelMetadataCommunityTag,
) -> String {
    match fresh(
        fixture
            .store
            .check(definition, &limits(), &op())
            .await
            .expect("check"),
    ) {
        Checked::Failure { diagnostic, .. } => diagnostic,
        other => panic!("expected a validation failure, got {other:?}"),
    }
}

/// Untagged metadata becomes tagged with every other tag and the content
/// kept, tagged metadata keeps its event, a second community gets its own tag,
/// and validation fails before the run and passes after.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn untagged_metadata_is_tagged_and_tagged_metadata_is_left_alone() {
    let f = fixture().await;
    let definition = ChannelMetadataCommunityTag::new(f.relay.clone(), true).expect("definition");
    let first = community(&f.pool, 0x10).await;
    let second = community(&f.pool, 0x20).await;
    // 30 channels is two batches of at most 25.
    let mut old = Vec::new();
    let mut current = Vec::new();
    for (community, count) in [(first, 20), (second, 10)] {
        for n in 0..count {
            let id = channel(&f.pool, community, &format!("channel-{n}")).await;
            if n % 3 == 0 {
                publish(&f, &f.relay, community, id, true, "").await;
                current.push((community, id, live(&f.pool, community, id).await));
            } else {
                publish(&f, &f.relay, community, id, false, "legacy-content").await;
                old.push((community, id, live(&f.pool, community, id).await));
            }
        }
    }
    let untagged = old.len() as i64;
    assert_eq!(untagged_total(&f.pool).await, untagged);

    let claim = started(&f, &definition).await;
    let diagnostic = validate_is_violated(&f, &definition).await;
    assert!(
        diagnostic.starts_with(&format!("{untagged} live channels")),
        "{diagnostic}"
    );

    let outcomes = run_batches(&f, &definition, &claim).await;
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    assert_eq!(
        f.store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    assert_eq!(untagged_total(&f.pool).await, 0);

    for (community, id, before) in &old {
        let after = live(&f.pool, *community, *id).await;
        assert!(has_tag(&after, *community), "{after:?}");
        assert_eq!(community_tags(&after).len(), 1);
        assert_ne!(after.id, before.id);
        assert_eq!(after.content, "legacy-content");
        assert!(after.created_at > before.created_at);
        let mut expected = before.tags.clone();
        let at = expected
            .iter()
            .position(|tag| tag[0] == "join_role")
            .expect("join_role")
            + 1;
        expected.insert(at, vec!["community".into(), community.to_string()]);
        assert_eq!(after.tags, expected, "every other tag is kept, in order");
    }
    for (community, id, before) in &current {
        assert_eq!(
            &live(&f.pool, *community, *id).await,
            before,
            "a tagged channel keeps its event"
        );
    }
    // The signer is the relay, and the old rows were retired, not duplicated.
    let strangers: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE kind = 39000 AND pubkey <> $1")
            .bind(f.relay.public_key().to_bytes().as_slice())
            .fetch_one(&f.pool)
            .await
            .expect("count");
    assert_eq!(strangers, 0);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE kind = 39000")
        .fetch_one(&f.pool)
        .await
        .expect("count");
    assert_eq!(
        rows, 30,
        "each re-sign replaces the live row; none is added"
    );
}

/// A batch the engine rolls back leaves no re-signed event behind, and the
/// run resumes from the committed checkpoint once the obstacle is gone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_batch_rolls_back_and_the_run_resumes() {
    let f = fixture().await;
    let definition = ChannelMetadataCommunityTag::new(f.relay.clone(), true).expect("definition");
    let open = community(&f.pool, 0x10).await;
    let fenced = community(&f.pool, 0x20).await;
    // 25 channels fill the first batch; the next batch holds one of `open`
    // and one of the community whose deletion is under way, which defers it.
    let mut channels = Vec::new();
    for n in 0..26 {
        let id = channel(&f.pool, open, &format!("open-{n}")).await;
        publish(&f, &f.relay, open, id, false, "").await;
        channels.push(id);
    }
    let blocked = channel(&f.pool, fenced, "fenced").await;
    publish(&f, &f.relay, fenced, blocked, false, "").await;
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(fenced.as_uuid())
        .execute(&f.pool)
        .await
        .expect("fence community");

    let first = started(&f, &definition).await;
    let outcome = f
        .store
        .run_batch(&definition, &first, &limits())
        .await
        .expect("first batch");
    assert!(
        matches!(outcome, BatchOutcome::Advanced { items: 25 }),
        "{outcome:?}"
    );
    let mut leftover = None;
    for id in &channels {
        if !has_tag(&live(&f.pool, open, *id).await, open) {
            assert!(leftover.replace(*id).is_none(), "one channel is left");
        }
    }
    let leftover = leftover.expect("the page of 25 left one channel");

    // The worker dies holding the claim: its next claim resumes at the
    // committed checkpoint.
    f.store.release(&first).await.expect("release");
    let second = claim(&f, &definition).await;
    let outcome = f
        .store
        .run_batch(&definition, &second, &limits())
        .await
        .expect("second batch");
    assert!(matches!(outcome, BatchOutcome::Failed(_)), "{outcome:?}");
    // The deferred batch rolled back the open channel it had already re-signed.
    let at_failure = live(&f.pool, open, leftover).await;
    assert!(
        !has_tag(&at_failure, open),
        "rolled back with its checkpoint"
    );
    assert_eq!(untagged_total(&f.pool).await, 2);

    sqlx::query("UPDATE communities SET deletion_state = 'active' WHERE id = $1")
        .bind(fenced.as_uuid())
        .execute(&f.pool)
        .await
        .expect("unfence community");
    f.store.release(&second).await.expect("release");
    let third = claim(&f, &definition).await;
    let outcomes = run_batches(&f, &definition, &third).await;
    assert!(
        matches!(
            outcomes.last(),
            Some(BatchOutcome::ReachedBound { items: 2 })
        ),
        "{outcomes:?}"
    );
    assert_eq!(
        f.store
            .validate_and_complete(&definition, &third, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    assert_eq!(untagged_total(&f.pool).await, 0);
    assert!(has_tag(&live(&f.pool, open, leftover).await, open));
    assert!(has_tag(&live(&f.pool, fenced, blocked).await, fenced));
}

/// A channel that was tagged between the page read and the lock keeps the
/// concurrent writer's event: the batch looks again behind the lock.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_tagged_before_the_lock_is_not_rewritten() {
    let f = fixture().await;
    let mut definition =
        ChannelMetadataCommunityTag::new(f.relay.clone(), true).expect("definition");
    let community = community(&f.pool, 0x10).await;
    let id = channel(&f.pool, community, "raced").await;
    publish(&f, &f.relay, community, id, false, "").await;

    let racer = Arc::new((
        f.pool.clone(),
        Db::from_pool(f.pool.clone()),
        f.relay.clone(),
    ));
    definition.after_page = Some(Arc::new({
        let racer = Arc::clone(&racer);
        move || {
            let racer = Arc::clone(&racer);
            Box::pin(async move {
                let (pool, db, relay) = &*racer;
                let channel = crate::channel::get_channel(pool, community, id)
                    .await
                    .expect("channel");
                let tags: Vec<Tag> = crate::channel::group_metadata_tags(&channel, &[], true)
                    .into_iter()
                    .map(|tag| Tag::parse(tag).expect("tag"))
                    .collect();
                let event = EventBuilder::new(Kind::Custom(39000), "")
                    .tags(tags)
                    .custom_created_at(nostr::Timestamp::now())
                    .sign_with_keys(relay)
                    .expect("sign");
                db.replace_addressable_event(Scope::Channel(community, id), &event)
                    .await
                    .expect("concurrent write");
            })
        }
    }));
    let claim = started(&f, &definition).await;
    let raced = {
        let outcomes = run_batches(&f, &definition, &claim).await;
        assert!(matches!(
            outcomes.last(),
            Some(BatchOutcome::ReachedBound { .. })
        ));
        live(&f.pool, community, id).await
    };
    assert_eq!(community_tags(&raced).len(), 1, "{raced:?}");
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE kind = 39000 AND channel_id = $1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .expect("count");
    assert_eq!(rows, 1, "the concurrent writer's event, nothing more");
}

/// What the backfill must not touch: a deleted channel, a community that is
/// gone, metadata another key signed, and channels created after the bound.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleted_gone_foreign_and_later_channels_are_not_touched() {
    let f = fixture().await;
    let definition = ChannelMetadataCommunityTag::new(f.relay.clone(), true).expect("definition");
    let active = community(&f.pool, 0x10).await;
    let gone = community(&f.pool, 0x20).await;

    let deleted = channel(&f.pool, active, "deleted").await;
    publish(&f, &f.relay, active, deleted, false, "").await;
    sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(active.as_uuid())
        .bind(deleted)
        .execute(&f.pool)
        .await
        .expect("delete channel");
    let foreign = channel(&f.pool, active, "foreign").await;
    let stranger = Keys::generate();
    publish(&f, &stranger, active, foreign, false, "").await;
    let in_gone = channel(&f.pool, gone, "in-a-gone-community").await;
    publish(&f, &f.relay, gone, in_gone, false, "").await;
    sqlx::query(
        "UPDATE communities SET deleted_at = now(), deletion_state = 'tombstone' WHERE id = $1",
    )
    .bind(gone.as_uuid())
    .execute(&f.pool)
    .await
    .expect("tombstone community");
    let mine = channel(&f.pool, active, "mine").await;
    publish(&f, &f.relay, active, mine, false, "").await;

    let claim = started(&f, &definition).await;
    // Created after the bound was captured: a later write path's, or a new
    // backfill's.
    let later = community(&f.pool, 0x30).await;
    let late = channel(&f.pool, later, "late").await;
    publish(&f, &f.relay, later, late, false, "").await;
    let before_deleted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE kind = 39000 AND channel_id = $1")
            .bind(deleted)
            .fetch_one(&f.pool)
            .await
            .expect("count");

    run_batches(&f, &definition, &claim).await;
    assert!(has_tag(&live(&f.pool, active, mine).await, active));
    for (community, id) in [(active, foreign), (gone, in_gone), (later, late)] {
        let after = live(&f.pool, community, id).await;
        assert!(!has_tag(&after, community), "{community} {id}: {after:?}");
    }
    let after_deleted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE kind = 39000 AND channel_id = $1")
            .bind(deleted)
            .fetch_one(&f.pool)
            .await
            .expect("count");
    assert_eq!(after_deleted, before_deleted);
    // None of those blocks completion: the late channel is past the bound,
    // the rest are not live channels of an active community under the relay.
    assert_eq!(
        f.store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
}

/// The re-signed kind:39000 follows the relay's `mentionable_groups` switch
/// like any kind it signs: a group whose live metadata still advertises
/// `mentionable` (published while the switch was on) is re-signed without the
/// flag when the switch is off, and keeps it when the switch is on. Its other
/// tags, the handle included, stay as published. The flag is both of its tags:
/// the bare `mentionable` and the `["t","mentionable"]` that
/// `#t:["mentionable"]` finds, so a withheld group matches neither. A stream's
/// or forum's own `mentionable` label is not that tag and stays either way.
/// Mutation: pass `true` to `withhold_unpublished_mentionable` whatever the
/// switch → the switch-off row is RED; drop the flag whatever the switch → the
/// switch-on row is RED; drop only the bare flag (leave `["t","mentionable"]`)
/// → the switch-off group's `t` assertion is RED; drop every
/// `["t","mentionable"]` whatever the channel type → the forum's and stream's
/// label assertion is RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_re_sign_follows_the_mentionable_switch() {
    for switch in [false, true] {
        let f = fixture().await;
        let definition =
            ChannelMetadataCommunityTag::new(f.relay.clone(), switch).expect("definition");
        let community = community(&f.pool, 0x10).await;
        let id = channel(&f.pool, community, "crew").await;
        sqlx::query(
            "UPDATE channels SET channel_type = 'group', mentionable = true, handle = 'crew' \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(id)
        .execute(&f.pool)
        .await
        .expect("a mentionable group");
        // The live metadata, signed while the switch was on, untagged.
        publish(&f, &f.relay, community, id, false, "").await;
        let before = live(&f.pool, community, id).await;
        let advertised = |live: &Live| live.tags.iter().any(|tag| tag == &["mentionable"]);
        let found_by_t = |live: &Live| live.tags.iter().any(|tag| tag == &["t", "mentionable"]);
        assert!(advertised(&before), "the fixture advertises the group");
        assert!(found_by_t(&before), "and `#t:[mentionable]` finds it");
        // A forum and a stream labelled `mentionable`: a label, not the flag.
        let mut labelled = Vec::new();
        for (kind, name) in [("forum", "notes"), ("stream", "chat")] {
            let id = channel(&f.pool, community, name).await;
            sqlx::query(
                "UPDATE channels SET channel_type = $3::channel_type, labels = ARRAY['mentionable'] \
                 WHERE community_id = $1 AND id = $2",
            )
            .bind(community.as_uuid())
            .bind(id)
            .bind(kind)
            .execute(&f.pool)
            .await
            .expect("a labelled channel");
            publish(&f, &f.relay, community, id, false, "").await;
            assert!(found_by_t(&live(&f.pool, community, id).await));
            labelled.push((kind, id));
        }

        let claim = started(&f, &definition).await;
        run_batches(&f, &definition, &claim).await;
        let after = live(&f.pool, community, id).await;
        assert_ne!(after.id, before.id, "re-signed");
        assert!(has_tag(&after, community));
        assert_eq!(advertised(&after), switch, "switch {switch}");
        assert_eq!(found_by_t(&after), switch, "switch {switch}");
        for (kind, id) in labelled {
            let after = live(&f.pool, community, id).await;
            assert!(has_tag(&after, community), "{kind} re-signed");
            assert!(
                found_by_t(&after),
                "the {kind}'s label stays: {:?}",
                after.tags
            );
        }
        assert!(
            after.tags.iter().any(|tag| tag == &["handle", "crew"]),
            "the other tags stay: {:?}",
            after.tags
        );
    }
}
