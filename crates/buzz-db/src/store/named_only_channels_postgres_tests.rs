//! `get_readable_named_only_channels` is three index-driven arms (a member's
//! non-legacy channels, the non-legacy open listed channels, and the unlisted
//! open channels a request names) deduplicated by id. It must return the same
//! rows and `opt_in` values as the single-predicate read it replaced, kept
//! here as the oracle.

use crate::channel_members::ReadableNamedOnlyChannel;
use crate::Db;
use buzz_core::CommunityId;
use nostr::Keys;
use sqlx::PgPool;
use uuid::Uuid;

/// The read as it was before the arms: every live channel of the community,
/// filtered by one predicate with a per-row membership check.
const ORACLE_SQL: &str = r#"
    SELECT c.id AS channel_id, c.channel_type::text AS channel_type,
           (NOT c.unlisted OR EXISTS (
              SELECT 1 FROM channel_members cm
              WHERE cm.community_id = c.community_id AND cm.channel_id = c.id
                AND cm.pubkey = $2 AND cm.removed_at IS NULL
           )) AS opt_in
    FROM channels c
    WHERE c.community_id = $1 AND c.deleted_at IS NULL
      AND (
        (
          c.channel_type NOT IN ('stream', 'forum', 'dm', 'workflow')
          AND (
            (c.visibility = 'open' AND (NOT c.unlisted OR c.id = ANY($3)))
            OR EXISTS (
              SELECT 1 FROM channel_members cm
              WHERE cm.community_id = c.community_id AND cm.channel_id = c.id
                AND cm.pubkey = $2 AND cm.removed_at IS NULL
            )
          )
        )
        OR (c.channel_type IN ('stream', 'forum', 'dm', 'workflow')
            AND c.visibility = 'open' AND c.unlisted AND c.id = ANY($3))
      )
"#;

struct Fixture {
    db: Db,
    pool: PgPool,
    community: CommunityId,
    reader: Keys,
    other: Keys,
}

/// How a channel is seeded.
struct Seed<'a> {
    name: &'a str,
    channel_type: &'a str,
    visibility: &'a str,
    unlisted: bool,
    deleted: bool,
}

impl<'a> Seed<'a> {
    fn new(name: &'a str, channel_type: &'a str, visibility: &'a str) -> Self {
        Self {
            name,
            channel_type,
            visibility,
            unlisted: false,
            deleted: false,
        }
    }

    fn unlisted(mut self) -> Self {
        self.unlisted = true;
        self
    }

    fn deleted(mut self) -> Self {
        self.deleted = true;
        self
    }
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
            .bind(format!("named-only-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .expect("insert community");
        Self {
            db: Db::from_pool(pool.clone()),
            pool,
            community,
            reader: Keys::generate(),
            other: Keys::generate(),
        }
    }

    /// Inserts a channel straight into the table, so every combination of type,
    /// visibility, unlisted and deleted is reachable. `members` are active.
    async fn channel(&self, seed: Seed<'_>, members: &[&Keys]) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels(community_id,id,name,channel_type,visibility,unlisted,deleted_at,created_by)
             VALUES($1,$2,$3,$4::channel_type,$5::channel_visibility,$6,
                    CASE WHEN $7 THEN NOW() END,$8)",
        )
        .bind(self.community.as_uuid())
        .bind(id)
        .bind(format!("{}-{id}", seed.name))
        .bind(seed.channel_type)
        .bind(seed.visibility)
        .bind(seed.unlisted)
        .bind(seed.deleted)
        .bind(Keys::generate().public_key().to_bytes().as_slice())
        .execute(&self.pool)
        .await
        .expect("insert channel");
        for member in members {
            self.member(id, member, false).await;
        }
        id
    }

    async fn member(&self, channel: Uuid, member: &Keys, removed: bool) {
        sqlx::query(
            "INSERT INTO channel_members(community_id,channel_id,pubkey,role,removed_at)
             VALUES($1,$2,$3,'member',CASE WHEN $4 THEN NOW() END)",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(member.public_key().to_bytes().as_slice())
        .bind(removed)
        .execute(&self.pool)
        .await
        .expect("insert member");
    }

    async fn read(&self, reader: &Keys, named: &[Uuid]) -> Vec<(Uuid, String, bool)> {
        sorted(
            self.db
                .get_readable_named_only_channels(
                    self.community,
                    &reader.public_key().to_bytes(),
                    named,
                )
                .await
                .expect("readable named-only channels")
                .into_iter()
                .map(
                    |ReadableNamedOnlyChannel {
                         id,
                         channel_type,
                         opt_in,
                     }| (id, channel_type, opt_in),
                )
                .collect(),
        )
    }

    async fn oracle(&self, reader: &Keys, named: &[Uuid]) -> Vec<(Uuid, String, bool)> {
        let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(ORACLE_SQL)
            .bind(self.community.as_uuid())
            .bind(reader.public_key().to_bytes().as_slice())
            .bind(named)
            .fetch_all(&self.pool)
            .await
            .expect("oracle read");
        sorted(rows)
    }
}

fn sorted<T: Ord>(mut rows: Vec<T>) -> Vec<T> {
    rows.sort_unstable();
    rows
}

fn expect(rows: &[(Uuid, &str, bool)]) -> Vec<(Uuid, String, bool)> {
    sorted(
        rows.iter()
            .map(|(id, channel_type, opt_in)| (*id, (*channel_type).to_owned(), *opt_in))
            .collect(),
    )
}

/// Every arm and every overlap between them, for a member and a stranger, with
/// and without names, against the oracle.
/// Mutation: drop any arm of `named_only_channels_sql`, `deleted_at IS NULL`
/// from one, `removed_at IS NULL` from the member arm, `c.unlisted` from the
/// named arm, or the `bool_or` of the dedupe → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_arms_return_what_the_single_predicate_read_returned() {
    let f = Fixture::new().await;
    let (reader, other) = (&f.reader, &f.other);

    // Arm (a): a member's non-legacy channels, listed or not, open or private.
    let member_private = f
        .channel(Seed::new("member-private", "system", "private"), &[reader])
        .await;
    let member_unlisted = f
        .channel(
            Seed::new("member-unlisted", "system", "open").unlisted(),
            &[reader],
        )
        .await;
    // Arms (a) and (b) together: a listed open channel the reader is in.
    let member_listed = f
        .channel(Seed::new("member-listed", "system", "open"), &[reader])
        .await;
    // Arm (b): listed open, not a member.
    let listed = f
        .channel(Seed::new("listed", "system", "open"), &[other])
        .await;
    // Arm (c): unlisted open, a non-member; named only.
    let unlisted_system = f
        .channel(Seed::new("unlisted", "system", "open").unlisted(), &[other])
        .await;
    // Arm (c) for a legacy type.
    let unlisted_stream = f
        .channel(Seed::new("unlisted", "stream", "open").unlisted(), &[other])
        .await;
    // A legacy unlisted channel the reader is in: named, with opt_in true.
    let unlisted_stream_member = f
        .channel(
            Seed::new("unlisted-member", "stream", "open").unlisted(),
            &[reader],
        )
        .await;
    // Never readable here: private channels of others, listed legacy
    // channels, deleted channels, DMs, a removed member.
    let private_other = f
        .channel(Seed::new("private-other", "system", "private"), &[other])
        .await;
    let listed_stream = f
        .channel(Seed::new("listed-stream", "stream", "open"), &[other])
        .await;
    let member_stream = f
        .channel(Seed::new("member-stream", "stream", "private"), &[reader])
        .await;
    let deleted_member = f
        .channel(
            Seed::new("deleted-member", "system", "private").deleted(),
            &[reader],
        )
        .await;
    let deleted_listed = f
        .channel(Seed::new("deleted-listed", "system", "open").deleted(), &[])
        .await;
    let deleted_unlisted = f
        .channel(
            Seed::new("deleted-unlisted", "stream", "open")
                .unlisted()
                .deleted(),
            &[],
        )
        .await;
    let dm = f
        .channel(Seed::new("dm", "dm", "private"), &[reader, other])
        .await;
    let removed_private = f
        .channel(Seed::new("removed-private", "system", "private"), &[other])
        .await;
    f.member(removed_private, reader, true).await;
    // A removed member of an unlisted open system channel is a stranger to it:
    // named only, opt_in false.
    let removed_unlisted = f
        .channel(
            Seed::new("removed-unlisted", "system", "open").unlisted(),
            &[other],
        )
        .await;
    f.member(removed_unlisted, reader, true).await;
    // A removed member of a listed one still finds it through the open arm.
    let removed_listed = f
        .channel(Seed::new("removed-listed", "system", "open"), &[other])
        .await;
    f.member(removed_listed, reader, true).await;

    let everything = [
        member_private,
        member_unlisted,
        member_listed,
        listed,
        unlisted_system,
        unlisted_stream,
        unlisted_stream_member,
        private_other,
        listed_stream,
        member_stream,
        deleted_member,
        deleted_listed,
        deleted_unlisted,
        dm,
        removed_private,
        removed_unlisted,
        removed_listed,
    ];

    // No names: the member's channels plus the listed open ones, and no
    // unlisted channel the reader is not in.
    assert_eq!(
        f.read(reader, &[]).await,
        expect(&[
            (member_private, "system", true),
            (member_unlisted, "system", true),
            (member_listed, "system", true),
            (listed, "system", true),
            (removed_listed, "system", true),
        ]),
        "empty `named`"
    );
    // A stranger gets only the listed open ones.
    let stranger = Keys::generate();
    assert_eq!(
        f.read(&stranger, &[]).await,
        expect(&[
            (member_listed, "system", true),
            (listed, "system", true),
            (removed_listed, "system", true),
        ]),
        "a stranger without names"
    );

    // Naming every channel adds each readable unlisted open one, with its
    // opt-in flag, and nothing that is private, deleted, DM, or listed legacy.
    assert_eq!(
        f.read(reader, &everything).await,
        expect(&[
            (member_private, "system", true),
            (member_unlisted, "system", true),
            (member_listed, "system", true),
            (listed, "system", true),
            (removed_listed, "system", true),
            (unlisted_system, "system", false),
            (unlisted_stream, "stream", false),
            (unlisted_stream_member, "stream", true),
            (removed_unlisted, "system", false),
        ]),
        "naming every channel"
    );

    // Each arm alone, by name.
    assert_eq!(
        f.read(&stranger, &[unlisted_stream]).await,
        expect(&[
            (member_listed, "system", true),
            (listed, "system", true),
            (removed_listed, "system", true),
            (unlisted_stream, "stream", false),
        ]),
        "a legacy unlisted channel, by name"
    );
    assert_eq!(
        f.read(reader, &[member_unlisted, unlisted_stream_member])
            .await,
        expect(&[
            (member_private, "system", true),
            (member_unlisted, "system", true),
            (member_listed, "system", true),
            (listed, "system", true),
            (removed_listed, "system", true),
            (unlisted_stream_member, "stream", true),
        ]),
        "a member's channel named too stays one row with opt_in true"
    );

    // The same rows and flags as the single-predicate read, for every reader
    // and a spread of names.
    for who in [reader, other, &stranger] {
        for named in [
            Vec::new(),
            everything.to_vec(),
            vec![unlisted_system],
            vec![unlisted_stream, deleted_unlisted, Uuid::new_v4()],
            vec![member_unlisted, removed_unlisted, dm, listed_stream],
        ] {
            assert_eq!(
                f.read(who, &named).await,
                f.oracle(who, &named).await,
                "{} names",
                named.len()
            );
        }
    }
}
