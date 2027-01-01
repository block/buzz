use nostr::{EventBuilder, Keys, Kind, Tag};

use super::*;
use crate::{event::EventQuery, test_support, Scope};

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ordinary_assignment_hashtags_are_visible() {
    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "plain_hashtags").await;
    let db = Db::from_pool(pool);
    let community = db
        .ensure_configured_community(Scope::Fleet, "hashtags.example")
        .await
        .unwrap()
        .id;
    let keys = Keys::generate();
    let mut query = EventQuery::for_community(community);
    query.git_reader = Some(Reader {
        pubkey: keys.public_key().to_bytes(),
        channel_ids: None,
    });
    let mut counts = Vec::new();
    for label in ["assignment", "unassignment"] {
        let note = EventBuilder::new(Kind::TextNote, format!("#{label}"))
            .tag(Tag::parse(["t", label]).unwrap())
            .sign_with_keys(&keys)
            .unwrap();
        db.insert_event(Scope::Home(community), &note)
            .await
            .unwrap();
        query.ids = Some(vec![note.id.to_bytes().to_vec()]);
        counts.push(db.count_events(query.scope(), &query).await.unwrap());
    }
    assert_eq!(counts, [1, 1]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn repository_scope_is_stamped_and_missing_roots_can_resolve_on_read() {
    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "repo_scope").await;
    let db = Db::from_pool(pool.clone());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let keys = Keys::generate();
    let coordinate = format!("30617:{}:example", keys.public_key().to_hex());

    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("repo-scope-{}.example", community.as_uuid()))
        .execute(&pool)
        .await
        .unwrap();

    let issue = EventBuilder::new(Kind::Custom(1621), "Example issue")
        .tag(Tag::parse(["a", &coordinate]).unwrap())
        .sign_with_keys(&keys)
        .unwrap();
    let assignment = EventBuilder::new(Kind::TextNote, "Example assignment")
        .tags([
            Tag::parse(["e", &issue.id.to_hex(), "", "root"]).unwrap(),
            Tag::parse(["a", &coordinate]).unwrap(),
            Tag::parse(["t", "assignment"]).unwrap(),
            Tag::parse(["prior", &"42".repeat(32)]).unwrap(),
        ])
        .sign_with_keys(&keys)
        .unwrap();
    let ordinary = EventBuilder::new(Kind::TextNote, "Example note")
        .sign_with_keys(&keys)
        .unwrap();
    let conflicting = EventBuilder::new(Kind::Custom(1111), "Conflicting addresses")
        .tags([
            Tag::parse(["A", &coordinate]).unwrap(),
            Tag::parse(["a", &format!("{coordinate}-other")]).unwrap(),
        ])
        .sign_with_keys(&keys)
        .unwrap();

    let stamp = |event_id: nostr::EventId| {
        let pool = &pool;
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT repo_coordinate FROM events WHERE community_id = $1 AND id = $2",
            )
            .bind(community.as_uuid())
            .bind(event_id.to_bytes().to_vec())
            .fetch_one(pool)
            .await
            .unwrap()
        }
    };
    let mut query = EventQuery::for_community(community);
    query.ids = Some(vec![assignment.id.to_bytes().to_vec()]);
    query.git_reader = Some(Reader {
        pubkey: keys.public_key().to_bytes(),
        channel_ids: None,
    });
    for event in [&ordinary, &assignment, &conflicting] {
        assert!(
            db.insert_event(Scope::Home(community), event)
                .await
                .unwrap()
                .1
        );
    }
    assert_eq!(stamp(ordinary.id).await.as_deref(), Some(""));
    assert_eq!(stamp(assignment.id).await, None);
    assert_eq!(stamp(conflicting.id).await, None);
    assert_eq!(db.count_events(query.scope(), &query).await.unwrap(), 0);

    assert!(
        db.insert_event(Scope::Home(community), &issue)
            .await
            .unwrap()
            .1
    );
    assert_eq!(stamp(issue.id).await.as_deref(), Some(coordinate.as_str()));
    assert_eq!(db.count_events(query.scope(), &query).await.unwrap(), 1);
    let events = db.query_events(query.scope(), &query).await.unwrap();
    assert_eq!(events[0].event.id, assignment.id);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unresolved_nip34_ancestor_prevents_reply_stamping() {
    assert_unresolved_root_hides_reply(unaddressed_issue(), true).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unresolved_nip34_ancestor_prevents_unstamped_reply_reads() {
    assert_unresolved_root_hides_reply(unaddressed_issue(), false).await;
}

fn unaddressed_issue() -> EventBuilder {
    EventBuilder::new(Kind::Custom(1621), "Issue without a repository address")
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unresolved_nip34_ancestor_comment_hint_cannot_borrow_reply_address() {
    let comment = EventBuilder::new(Kind::Custom(1111), "Comment without a repository address")
        .tag(Tag::parse(["K", "1621"]).unwrap());
    assert_unresolved_root_hides_reply(comment, true).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unresolved_nip34_ancestor_comment_hint_prevents_unstamped_reply_reads() {
    let comment = EventBuilder::new(Kind::Custom(1111), "Comment without a repository address")
        .tag(Tag::parse(["k", "1621"]).unwrap());
    assert_unresolved_root_hides_reply(comment, false).await;
}

async fn assert_unresolved_root_hides_reply(root: EventBuilder, root_first: bool) {
    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "unresolved_nip34").await;
    let db = Db::from_pool(pool.clone());
    let community = db
        .ensure_configured_community(Scope::Fleet, "unresolved-nip34.example")
        .await
        .unwrap()
        .id;
    let keys = Keys::generate();
    let address = format!("30617:{}:example", keys.public_key().to_hex());
    let announcement = EventBuilder::new(Kind::Custom(30617), "Public repository")
        .tag(Tag::parse(["d", "example"]).unwrap())
        .sign_with_keys(&keys)
        .unwrap();
    let ordinary = EventBuilder::new(Kind::Custom(1111), "Ordinary comment")
        .sign_with_keys(&keys)
        .unwrap();
    let root = root.sign_with_keys(&keys).unwrap();
    let reply = EventBuilder::new(Kind::TextNote, "Reply claiming the public repository")
        .tags([
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
            Tag::parse(["a", &address]).unwrap(),
        ])
        .sign_with_keys(&keys)
        .unwrap();
    let related_events = if root_first {
        [&root, &reply]
    } else {
        [&reply, &root]
    };
    for event in [&announcement, &ordinary].into_iter().chain(related_events) {
        assert!(
            db.insert_event(Scope::Home(community), event)
                .await
                .unwrap()
                .1
        );
    }
    let stamp = |id: nostr::EventId| {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT repo_coordinate FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(id.to_bytes().to_vec())
        .fetch_one(&pool)
    };
    assert_eq!(stamp(ordinary.id).await.unwrap().as_deref(), Some(""));
    assert_eq!(stamp(root.id).await.unwrap(), None);
    assert_eq!(stamp(reply.id).await.unwrap(), None);

    let mut query = EventQuery::for_community(community);
    query.git_reader = Some(Reader {
        pubkey: Keys::generate().public_key().to_bytes(),
        channel_ids: None,
    });
    query.ids = Some(vec![announcement.id.to_bytes().to_vec()]);
    assert_eq!(db.count_events(query.scope(), &query).await.unwrap(), 1);
    query.ids = Some(vec![reply.id.to_bytes().to_vec()]);
    assert!(db
        .query_events(query.scope(), &query)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(db.count_events(query.scope(), &query).await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ref_state_addresses_stamp_the_ref_state_coordinate() {
    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "repo_ref_state").await;
    let db = Db::from_pool(pool.clone());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let keys = Keys::generate();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("repo-ref-state-{}.example", community.as_uuid()))
        .execute(&pool)
        .await
        .unwrap();

    let address = format!("30618:{}:example", keys.public_key().to_hex());
    let deletion = EventBuilder::new(Kind::EventDeletion, "")
        .tag(Tag::parse(["a", &address]).unwrap())
        .sign_with_keys(&keys)
        .unwrap();
    let malformed = EventBuilder::new(Kind::EventDeletion, "")
        .tag(Tag::parse(["a", "30618"]).unwrap())
        .sign_with_keys(&keys)
        .unwrap();
    for event in [&deletion, &malformed] {
        assert!(needs_audience_lookup(event));
        assert!(
            db.insert_event(Scope::Home(community), event)
                .await
                .unwrap()
                .1
        );
    }
    let stamp = |event_id: nostr::EventId| {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT repo_coordinate FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(event_id.to_bytes().to_vec())
        .fetch_one(&pool)
    };
    // Ref-state is addressed by registry name, as its own stamp is.
    assert_eq!(
        stamp(deletion.id).await.unwrap().as_deref(),
        Some("30618:example")
    );
    assert_eq!(stamp(malformed.id).await.unwrap(), None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn distinct_ancestry_budget_accepts_shared_parents_and_rejects_cycles() {
    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "repo_ancestry").await;
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let keys = Keys::generate();
    let coordinate = format!("30617:{}:example", keys.public_key().to_hex());
    let mut tx = pool.begin().await.unwrap();
    // Exercise the resolver against synthetic historical rows, including a
    // cycle that normal signed event IDs cannot express.
    sqlx::query(
        "CREATE TEMP TABLE events (
            community_id uuid, id bytea PRIMARY KEY, kind int, tags jsonb,
            d_tag text, pubkey bytea, created_at timestamptz, repo_coordinate text
         ) ON COMMIT DROP",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    for marked in [false, true] {
        let id = |n| format!("{:064x}", n + if marked { 1000 } else { 0 });
        let root = id(1);
        for n in 1..=129 {
            let tags = if n == 1 {
                serde_json::json!([["a", coordinate]])
            } else if marked {
                serde_json::json!([["e", root, "", "root"], ["e", id(n - 1), "", "reply"]])
            } else {
                serde_json::json!([["e", root], ["e", id(n - 1)]])
            };
            sqlx::query(
                "INSERT INTO events VALUES ($1, decode($2, 'hex'), $3, $4, NULL, $5, now())",
            )
            .bind(community.as_uuid())
            .bind(id(n))
            // The second issue resolves through the first issue's address.
            .bind(if n <= 2 { 1621 } else { 1 })
            .bind(tags)
            .bind(keys.public_key().to_bytes().to_vec())
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        for (n, expected) in [
            (2, Some(coordinate.as_str())),
            (21, Some(coordinate.as_str())),
            (128, Some(coordinate.as_str())),
            (129, None),
        ] {
            let actual = resolve_ancestry(&mut tx, community, &id(n)).await;
            assert_eq!(actual.as_deref(), expected, "marked={marked}, nodes={n}");
        }
        sqlx::query("UPDATE events SET tags = $1 WHERE id = decode($2, 'hex')")
            .bind(serde_json::json!([["a", coordinate], ["e", id(2)]]))
            .bind(&root)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(resolve_ancestry(&mut tx, community, &id(2)).await, None);
    }
}

async fn resolve_ancestry(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    community: CommunityId,
    event_id: &str,
) -> Option<String> {
    let mut query = QueryBuilder::new("SELECT ");
    push_resolve_coordinate(&mut query, "candidate");
    query
        .push(" FROM events candidate WHERE candidate.community_id = ")
        .push_bind(community.as_uuid())
        .push(" AND candidate.id = decode(")
        .push_bind(event_id)
        .push(", 'hex')");
    query
        .build_query_scalar()
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}

/// Records the relay's discussion trace, as an instrumented relay logs it.
#[derive(Clone, Default)]
struct TraceRecords(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TraceRecords {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Record<'a>(&'a mut Vec<String>);
        impl tracing::field::Visit for Record<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "record" {
                    self.0.push(format!("{value:?}"));
                }
            }
        }
        if event.metadata().target() == "buzz_discussion_audience" {
            event.record(&mut Record(&mut self.0.lock().unwrap()));
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn agent_stream_traces_its_owner_once() {
    use crate::channel::{ChannelType, ChannelVisibility, NewChannel};
    use tracing_subscriber::prelude::*;

    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "agent_owner").await;
    let db = Db::from_pool(pool.clone());
    let community = db
        .ensure_configured_community(Scope::Fleet, "agent-owner.example")
        .await
        .unwrap()
        .id;
    let agent = Keys::generate();
    let creator = agent.public_key().to_bytes();
    let owner = Keys::generate().public_key().to_bytes();
    for key in [&creator, &owner] {
        crate::user::ensure_user(&pool, community, key)
            .await
            .unwrap();
    }
    crate::user::set_agent_owner(&pool, community, &creator, &owner)
        .await
        .unwrap();

    trace::set_enabled(true);
    let owner_label = trace::actor(&owner);
    for (name, members) in [("named", vec![owner.to_vec()]), ("unnamed", vec![])] {
        let records = TraceRecords::default();
        let _trace =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(records.clone()));
        let channel = Uuid::new_v4();
        let event = EventBuilder::new(Kind::Custom(9007), "")
            .tags([
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["name", name]).unwrap(),
            ])
            .sign_with_keys(&agent)
            .unwrap();
        db.create_channel_with_event(
            Scope::Channel(community, channel),
            NewChannel {
                name,
                channel_type: ChannelType::Stream,
                visibility: ChannelVisibility::Private,
                description: None,
                created_by: &creator,
                ttl_seconds: None,
                labels: &[],
                unlisted: false,
                admin_adds: false,
                handle: None,
                mentionable: false,
                members: &members,
            },
            &event,
        )
        .await
        .unwrap();
        let facts: Vec<_> = records
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|step| {
                let action = &step["action"];
                action["type"] == "member"
                    && action["reader"] == owner_label.as_str()
                    && action["channel"] == channel.to_string()
            })
            .map(|step| step["action"]["present"].clone())
            .collect();
        assert_eq!(facts, [true], "{name} owner");
    }
}

// Deleting a bound private channel withholds its discussion as unbound, and
// the trace must say so: replay of a bind, a delete and a read must pass.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_a_bound_channel_traces_the_lost_binding() {
    deleted_binding_replays(false).await;
}

// The same when the pin row is gone and the gate binds through the
// announcement's `buzz-channel` tag, as after a released reservation.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_a_tag_bound_channel_traces_the_lost_binding() {
    deleted_binding_replays(true).await;
}

async fn deleted_binding_replays(released: bool) {
    use buzz_conformance::discussion::{check_discussion_trace, Coverage, DiscussionStep};
    use tracing_subscriber::prelude::*;

    trace::set_enabled(true);
    let records = TraceRecords::default();
    let _trace =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(records.clone()));
    assert!(trace::enabled());

    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "repo_delete").await;
    let db = Db::from_pool(pool.clone());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let (owner, reader) = (Keys::generate(), Keys::generate());
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("repo-delete-{}.example", community.as_uuid()))
        .execute(&pool)
        .await
        .unwrap();
    let channel = crate::channel::create_channel(
        &pool,
        community,
        "bound",
        crate::channel::ChannelType::Stream,
        crate::channel::ChannelVisibility::Private,
        None,
        &owner.public_key().to_bytes(),
        None,
        &[],
        false,
    )
    .await
    .unwrap()
    .id;
    let repo = buzz_core::governance::RepoCoordinate {
        owner: owner.public_key().to_hex(),
        name: "example".into(),
    };
    sqlx::query(
        "INSERT INTO git_repo_names (community_id, repo_id, owner_pubkey, channel_id) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .bind(channel)
    .execute(&pool)
    .await
    .unwrap();
    let mut tx = crate::begin_community_write_transaction(
        &pool,
        community,
        crate::observability::WriterOperation::Authorization,
    )
    .await
    .unwrap();
    assert_eq!(
        crate::git_land::bind_channel(&mut tx, &repo, None)
            .await
            .unwrap(),
        Some(channel)
    );
    tx.commit().await.unwrap();
    if released {
        let announcement = EventBuilder::new(Kind::Custom(30617), "")
            .tags([
                Tag::parse(["d", &repo.name]).unwrap(),
                Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        assert!(
            db.insert_event(Scope::Home(community), &announcement)
                .await
                .unwrap()
                .1
        );
        assert_eq!(
            crate::git_repo::release_repo_name(&pool, community, &repo.name, &repo.owner)
                .await
                .unwrap(),
            1
        );
    }
    // An unrelated announcement whose malformed tag the delete must not cast.
    let malformed = EventBuilder::new(Kind::Custom(30617), "")
        .tags([
            Tag::parse(["d", "malformed"]).unwrap(),
            Tag::parse(["buzz-channel", "not-a-uuid"]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    assert!(
        db.insert_event(Scope::Home(community), &malformed)
            .await
            .unwrap()
            .1
    );
    // A `d` that is not a repository name reads as the repository through the
    // coordinate split, so the delete must not unbind it as a second repo.
    let not_a_name = EventBuilder::new(Kind::Custom(30617), "")
        .tags([
            Tag::parse(["d", &format!("{}:extra", repo.name)]).unwrap(),
            Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    assert!(
        db.insert_event(Scope::Home(community), &not_a_name)
            .await
            .unwrap()
            .1
    );
    let issue = EventBuilder::new(Kind::Custom(1621), "Example issue")
        .tag(Tag::parse(["a", &repo.to_string()]).unwrap())
        .sign_with_keys(&owner)
        .unwrap();
    assert!(
        db.insert_event(Scope::Home(community), &issue)
            .await
            .unwrap()
            .1
    );

    assert!(
        crate::channel::soft_delete_channel(&pool, community, channel)
            .await
            .unwrap()
    );
    let mut query = EventQuery::for_community(community);
    query.ids = Some(vec![issue.id.to_bytes().to_vec()]);
    query.git_reader = Some(Reader {
        pubkey: reader.public_key().to_bytes(),
        channel_ids: None,
    });
    assert!(db
        .query_events(query.scope(), &query)
        .await
        .unwrap()
        .is_empty());

    let steps: Vec<DiscussionStep> = records
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|record| serde_json::from_str(record).unwrap())
        .collect();
    let unbound = serde_json::json!({
        "type": "bind", "community": community.as_uuid(),
        "repo": blake3::hash(repo.to_string().as_bytes()).to_hex().to_string(),
        "channel": null,
    });
    let unbinds: Vec<serde_json::Value> = records
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|record| serde_json::from_str::<serde_json::Value>(record).unwrap()["action"].clone())
        .filter(|action| action["type"] == "bind" && action["channel"].is_null())
        .collect();
    assert_eq!(
        unbinds,
        [unbound],
        "the delete must trace exactly one bind {{channel: null}}"
    );
    let kinds = ["visibility", "bind", "stamp", "deliver", "pass"];
    let coverage = Coverage {
        kinds: &kinds,
        seams: &["req_history"],
    };
    check_discussion_trace(&steps, coverage).unwrap();
}

// A pin outranks a stale announcement tag: deleting the tagged channel must
// not unbind a repository the read gate still binds elsewhere.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_a_stale_tagged_channel_keeps_the_pinned_binding() {
    use tracing_subscriber::prelude::*;

    trace::set_enabled(true);
    let records = TraceRecords::default();
    let _trace =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(records.clone()));
    assert!(trace::enabled());

    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "repo_stale_tag").await;
    let db = Db::from_pool(pool.clone());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let owner = Keys::generate();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("repo-stale-tag-{}.example", community.as_uuid()))
        .execute(&pool)
        .await
        .unwrap();
    let mut channels = Vec::new();
    for name in ["tagged", "pinned"] {
        channels.push(
            crate::channel::create_channel(
                &pool,
                community,
                name,
                crate::channel::ChannelType::Stream,
                crate::channel::ChannelVisibility::Private,
                None,
                &owner.public_key().to_bytes(),
                None,
                &[],
                false,
            )
            .await
            .unwrap()
            .id,
        );
    }
    let (tagged, pinned) = (channels[0], channels[1]);
    let repo = buzz_core::governance::RepoCoordinate {
        owner: owner.public_key().to_hex(),
        name: "example".into(),
    };
    sqlx::query(
        "INSERT INTO git_repo_names (community_id, repo_id, owner_pubkey, channel_id) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .bind(pinned)
    .execute(&pool)
    .await
    .unwrap();
    let announcement = EventBuilder::new(Kind::Custom(30617), "")
        .tags([
            Tag::parse(["d", &repo.name]).unwrap(),
            Tag::parse(["buzz-channel", &tagged.to_string()]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    assert!(
        db.insert_event(Scope::Home(community), &announcement)
            .await
            .unwrap()
            .1
    );

    assert!(
        crate::channel::soft_delete_channel(&pool, community, tagged)
            .await
            .unwrap()
    );
    let unbinds: Vec<serde_json::Value> = records
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|record| serde_json::from_str::<serde_json::Value>(record).unwrap()["action"].clone())
        .filter(|action| action["type"] == "bind" && action["channel"].is_null())
        .collect();
    assert!(
        unbinds.is_empty(),
        "deleting the stale tag's channel must not unbind: {unbinds:?}"
    );
}

// A writer posts in a channel but reads nothing there, so the trace must
// record a writer as a non-member, and a member <-> writer role change must
// reach the replay's facts as a membership change.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_writer_role_change_traces_read_membership() {
    use buzz_conformance::discussion::{check_discussion_trace, Coverage, DiscussionStep};
    use buzz_core::channel::MemberRole;
    use tracing_subscriber::prelude::*;

    trace::set_enabled(true);
    let records = TraceRecords::default();
    let _trace =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(records.clone()));
    assert!(trace::enabled());

    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "repo_writer").await;
    let db = Db::from_pool(pool.clone());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let (owner, reader) = (Keys::generate(), Keys::generate());
    let (owner_key, reader_key) = (
        owner.public_key().to_bytes(),
        reader.public_key().to_bytes(),
    );
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("repo-writer-{}.example", community.as_uuid()))
        .execute(&pool)
        .await
        .unwrap();
    let channel = crate::channel::create_channel(
        &pool,
        community,
        "bound",
        crate::channel::ChannelType::Stream,
        crate::channel::ChannelVisibility::Private,
        None,
        &owner_key,
        None,
        &[],
        false,
    )
    .await
    .unwrap()
    .id;
    let repo = buzz_core::governance::RepoCoordinate {
        owner: owner.public_key().to_hex(),
        name: "example".into(),
    };
    sqlx::query(
        "INSERT INTO git_repo_names (community_id, repo_id, owner_pubkey, channel_id) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .bind(channel)
    .execute(&pool)
    .await
    .unwrap();
    let mut tx = crate::begin_community_write_transaction(
        &pool,
        community,
        crate::observability::WriterOperation::Authorization,
    )
    .await
    .unwrap();
    assert_eq!(
        crate::git_land::bind_channel(&mut tx, &repo, None)
            .await
            .unwrap(),
        Some(channel)
    );
    tx.commit().await.unwrap();
    let issue = EventBuilder::new(Kind::Custom(1621), "Example issue")
        .tag(Tag::parse(["a", &repo.to_string()]).unwrap())
        .sign_with_keys(&owner)
        .unwrap();
    assert!(
        db.insert_event(Scope::Home(community), &issue)
            .await
            .unwrap()
            .1
    );

    let mut query = EventQuery::for_community(community);
    query.ids = Some(vec![issue.id.to_bytes().to_vec()]);
    query.git_reader = Some(Reader {
        pubkey: reader_key,
        channel_ids: None,
    });
    // Member, then writer, then member again: the gate reads the issue only
    // with read membership.
    for (role, reads) in [
        (MemberRole::Member, 1),
        (MemberRole::Writer, 0),
        (MemberRole::Member, 1),
    ] {
        crate::channel_members::put_member(
            &pool,
            community,
            channel,
            &reader_key,
            Some(role),
            Some(&owner_key),
        )
        .await
        .unwrap();
        assert_eq!(
            db.query_events(query.scope(), &query).await.unwrap().len(),
            reads,
            "{role:?}"
        );
    }

    let actions: Vec<serde_json::Value> = records
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|record| serde_json::from_str::<serde_json::Value>(record).unwrap()["action"].clone())
        .collect();
    let reader_label = trace::actor(&reader_key);
    let facts: Vec<&serde_json::Value> = actions
        .iter()
        .filter(|action| action["type"] == "member" && action["reader"] == reader_label.as_str())
        .map(|action| &action["present"])
        .collect();
    assert_eq!(facts, [true, false, true], "the reader's membership facts");
    let decisions: Vec<&serde_json::Value> = actions
        .iter()
        .filter(|action| action["type"] == "deliver" && action["reader"] == reader_label.as_str())
        .map(|action| &action["required"][0]["member"])
        .collect();
    assert_eq!(
        decisions,
        [true, false, true],
        "the decisions' read membership"
    );

    let steps: Vec<DiscussionStep> = records
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|record| serde_json::from_str(record).unwrap())
        .collect();
    let kinds = [
        "visibility",
        "bind",
        "stamp",
        "member",
        "evict",
        "deliver",
        "pass",
    ];
    let coverage = Coverage {
        kinds: &kinds,
        seams: &["req_history"],
    };
    check_discussion_trace(&steps, coverage).unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn traced_count_caps_total_observations_even_when_all_are_visible() {
    use tracing_subscriber::prelude::*;

    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "count_cap").await;
    let db = Db::from_pool(pool);
    let community = db
        .ensure_configured_community(Scope::Fleet, "count.example")
        .await
        .unwrap()
        .id;
    sqlx::query(
        "INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,received_at,repo_coordinate,channel_id)
         SELECT $1, decode(lpad(to_hex(i),64,'0'),'hex'), $2, now(), 1, '[]'::jsonb, '',
                decode(repeat('00',64),'hex'), now(), '', $3 FROM generate_series(1,1025) i",
    )
    .bind(community.as_uuid())
    .bind(Keys::generate().public_key().to_bytes().to_vec())
    .bind(crate::HOME_CHANNEL_ID)
    .execute(db.pool()).await.unwrap();
    let mut q = EventQuery::for_community(community);
    q.kinds = Some(vec![1]);
    q.git_reader = Some(Reader {
        pubkey: [42; 32],
        channel_ids: None,
    });
    trace::set_enabled(true);
    let records = TraceRecords::default();
    let _trace =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(records.clone()));
    assert!(trace::enabled());
    assert_eq!(db.count_events(q.scope(), &q).await.unwrap(), 1025);
    let actions: Vec<_> = records
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|r| serde_json::from_str::<serde_json::Value>(r).unwrap()["action"].clone())
        .collect();
    assert_eq!(
        actions.iter().filter(|a| a["type"] == "deliver").count(),
        1024
    );
    assert_eq!(actions.last().unwrap()["candidates"], 1025);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn owner_grant_to_a_nonmember_traces_membership() {
    use crate::channel_owner_grant::{ChannelSelector, GrantRequest, OwnerGrant, OwnerGrantInput};
    use tracing_subscriber::prelude::*;

    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "owner_trace").await;
    let db = Db::from_pool(pool.clone());
    let community = db
        .ensure_configured_community(Scope::Fleet, "owner-trace.example")
        .await
        .unwrap()
        .id;
    let operator = Keys::generate().public_key().to_bytes();
    let receiver = Keys::generate().public_key().to_bytes();
    crate::user::ensure_user(&pool, community, &receiver)
        .await
        .unwrap();
    let channel = crate::channel::create_channel(
        &pool,
        community,
        "private",
        crate::channel::ChannelType::Stream,
        crate::channel::ChannelVisibility::Private,
        None,
        &operator,
        None,
        &[],
        false,
    )
    .await
    .unwrap()
    .id;

    trace::set_enabled(true);
    let records = TraceRecords::default();
    let _trace =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(records.clone()));
    assert!(trace::enabled());
    let grant = db
        .grant_channel_owner(
            Scope::Channel(community, channel),
            &OwnerGrantInput {
                request: GrantRequest {
                    community_id: community,
                    request_id: Uuid::new_v4(),
                    actor_pubkey: &operator,
                    receiver: &receiver,
                    reason: None,
                    channel: ChannelSelector::Id(channel),
                },
                channel_id: channel,
            },
        )
        .await
        .unwrap();
    assert!(matches!(grant, OwnerGrant::Granted(receipt) if receipt.prior_role.is_none()));
    let members: Vec<_> = records
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|r| serde_json::from_str::<serde_json::Value>(r).unwrap()["action"].clone())
        .filter(|a| a["type"] == "member")
        .collect();
    assert_eq!(
        members,
        [serde_json::json!({
            "type": "member", "community": community.as_uuid(), "reader": trace::actor(&receiver),
            "channel": channel, "present": true
        })]
    );
}
