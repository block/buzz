//! `scripts/maintenance/remove-deleted-reactions-and-edits.sql` removes the
//! reactions and edits that old deletions left live, and nothing else.

use std::collections::BTreeSet;
use std::future::Future;
use std::process::Stdio;

use sqlx::PgPool;
use tokio::process::{Child, Command};
use uuid::Uuid;

use crate::test_support::{set_deletion_state, wait_for_lock_wait, ScratchDb};

const REACTION: i32 = 7;
const MESSAGE: i32 = 9;
const EDIT: i32 = 40003;
const STANDARD: i32 = 5;
const GROUP: i32 = 9005;

/// A migrated database to run the script on.
struct Fixture {
    pool: PgPool,
    scratch: ScratchDb,
}

impl Fixture {
    async fn new(prefix: &str) -> Self {
        let (pool, scratch) =
            ScratchDb::migrated(&crate::test_support::database_url(), prefix).await;
        Self { pool, scratch }
    }

    /// A database at the last migration of relay 0.3.0, the oldest relay that
    /// the script supports.
    async fn at_relay_0_3_0(prefix: &str) -> Self {
        let (pool, scratch) =
            ScratchDb::migrated_through(&crate::test_support::database_url(), prefix, 86).await;
        Self { pool, scratch }
    }

    async fn community(&self) -> Community<'_> {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(format!("removal-{}.example", id.simple()))
            .execute(&self.pool)
            .await
            .expect("insert community");
        Community {
            id,
            channel: Uuid::new_v4(),
            pool: &self.pool,
        }
    }

    /// Start the script as a role whose default isolation level would hide
    /// what commits while the script waits for a lock.
    fn start_script(&self) -> Child {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/maintenance/remove-deleted-reactions-and-edits.sql");
        Command::new("psql")
            .args(["-X", "-A", "-t", "-q", "-f"])
            .arg(script)
            .arg("--dbname")
            .arg(self.scratch.url())
            .env(
                "PGOPTIONS",
                r"-c default_transaction_isolation=repeatable\ read",
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start psql")
    }

    /// Run the script to its end, where nothing is left to remove, and return
    /// how many rows it says it removed.
    async fn run_script(&self) -> u32 {
        finish(self.start_script()).await
    }

    /// Run the script, and make `change` while it waits for the lock of
    /// `community`. Return how many rows it says it removed.
    async fn run_script_during(&self, community: Uuid, change: impl Future<Output = ()>) -> u32 {
        let mut lock = self.pool.begin().await.expect("begin");
        sqlx::query(
            "SELECT pg_advisory_xact_lock( \
                 hashtextextended('buzz-community-deletion:' || $1::text, 0))",
        )
        .bind(community)
        .execute(&mut *lock)
        .await
        .expect("lock the community");
        let script = self.start_script();
        wait_for_lock_wait(&self.pool, "psql").await;
        change.await;
        lock.commit().await.expect("release the community");
        finish(script).await
    }

    /// For each queued search change, whether it is for `message`.
    async fn queued(&self) -> Vec<bool> {
        sqlx::query_scalar("SELECT event_id = sha256('message') FROM search_outbox")
            .fetch_all(&self.pool)
            .await
            .expect("read the search outbox")
    }
}

async fn finish(script: Child) -> u32 {
    let output = script.wait_with_output().await.expect("run psql");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "0");
    stderr
        .split_once("removed ")
        .and_then(|(_, rest)| rest.split(' ').next()?.parse().ok())
        .unwrap_or_else(|| panic!("no count in {stderr}"))
}

/// A community with one channel, whose events are named by a label.
struct Community<'a> {
    id: Uuid,
    channel: Uuid,
    pool: &'a PgPool,
}

/// An event row: its ID is the hash of `name`, its signer the hash of
/// `author`, and it was created and received `at` seconds after a fixed time.
struct Row<'a> {
    name: &'a str,
    kind: i32,
    author: &'a str,
    at: i32,
    /// Names in its `e` tags, in order.
    targets: &'a [&'a str],
}

/// An event by `author`, at time 0, that names nothing.
fn event<'a>(name: &'a str, kind: i32, author: &'a str) -> Row<'a> {
    Row {
        name,
        kind,
        author,
        at: 0,
        targets: &[],
    }
}

impl<'a> Row<'a> {
    fn at(self, at: i32) -> Self {
        Self { at, ..self }
    }

    fn naming(self, targets: &'a [&'a str]) -> Self {
        Self { targets, ..self }
    }
}

impl Community<'_> {
    async fn insert(&self, row: Row<'_>) {
        self.insert_in(self.channel, row).await;
    }

    async fn insert_in(&self, channel: Uuid, row: Row<'_>) {
        sqlx::query(
            "INSERT INTO events \
             (community_id, id, pubkey, created_at, received_at, kind, tags, content, sig, channel_id) \
             SELECT $1, sha256($2::bytea), sha256($3::bytea), at, at, $5, \
                    (SELECT coalesce(jsonb_agg(jsonb_build_array('e', encode(sha256(t::bytea), 'hex')) \
                                               ORDER BY n), '[]') \
                     FROM unnest($6::text[]) WITH ORDINALITY AS u(t, n)), \
                    '+', '', $7 \
             FROM (SELECT '2026-10-01Z'::timestamptz + make_interval(secs => $4) AS at) moment",
        )
        .bind(self.id)
        .bind(row.name)
        .bind(row.author)
        .bind(row.at)
        .bind(row.kind)
        .bind(row.targets)
        .bind(channel)
        .execute(self.pool)
        .await
        .expect("insert event");
    }

    async fn message(&self) {
        self.insert(event("message", MESSAGE, "author")).await;
    }

    /// A live event of `kind` by `author`, then a deletion of it by the same
    /// author that never applied.
    async fn unapplied(&self, name: &str, kind: i32, at: i32) {
        self.insert(event(name, kind, "author").at(at).naming(&["message"]))
            .await;
        let deletion = format!("deletion of {name}");
        self.insert(
            event(&deletion, STANDARD, "author")
                .at(at + 1)
                .naming(&[name]),
        )
        .await;
    }

    async fn soft_delete(&self, name: &str) {
        sqlx::query(
            "UPDATE events SET deleted_at = '2026-10-02Z' \
             WHERE community_id = $1 AND id = sha256($2::bytea)",
        )
        .bind(self.id)
        .bind(name)
        .execute(self.pool)
        .await
        .expect("soft-delete event");
    }

    /// Those of `names` that are live.
    async fn live(&self, names: &[&str]) -> BTreeSet<String> {
        sqlx::query_scalar(
            "SELECT name FROM unnest($2::text[]) AS name \
             JOIN events e ON e.community_id = $1 AND e.id = sha256(name::bytea) \
             WHERE e.deleted_at IS NULL",
        )
        .bind(self.id)
        .bind(names)
        .fetch_all(self.pool)
        .await
        .expect("read live events")
        .into_iter()
        .collect()
    }
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// Every way a stored deletion can apply to a live reaction or edit, in two
/// communities. A rerun finds nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn script_removes_what_a_deletion_left_live() {
    let f = Fixture::new("removal_repair").await;
    let (first, second) = (f.community().await, f.community().await);
    for community in [&first, &second] {
        community.message().await;
        community.unapplied("own reaction", REACTION, 10).await;
        community.unapplied("own edit", EDIT, 10).await;
        for name in ["owned a", "owned b", "moderated"] {
            community
                .insert(event(name, REACTION, "agent").at(20).naming(&["message"]))
                .await;
        }
        // One kind 5 names two targets of an agent that its signer owns.
        community
            .insert(
                event("by owner", STANDARD, "owner")
                    .at(21)
                    .naming(&["owned a", "owned b"]),
            )
            .await;
        community
            .insert(
                event("by admin", GROUP, "admin")
                    .at(21)
                    .naming(&["moderated"]),
            )
            .await;
    }
    sqlx::query(
        "INSERT INTO reactions \
         (community_id, event_created_at, event_id, pubkey, emoji, reaction_event_id) \
         SELECT $1, now(), sha256('message'), sha256('author'), name, sha256(name::bytea) \
         FROM unnest(ARRAY['own reaction', 'untouched']) AS name",
    )
    .bind(first.id)
    .execute(&f.pool)
    .await
    .expect("seed reactions");

    assert_eq!(f.run_script().await, 10);
    assert_eq!(f.run_script().await, 0);
    let all = [
        "message",
        "own reaction",
        "own edit",
        "owned a",
        "owned b",
        "moderated",
    ];
    for community in [&first, &second] {
        assert_eq!(community.live(&all).await, set(&["message"]));
    }
    let active: Vec<String> =
        sqlx::query_scalar("SELECT emoji FROM reactions WHERE removed_at IS NULL")
            .fetch_all(&f.pool)
            .await
            .expect("read reactions");
    assert_eq!(active, ["untouched"]);
}

/// Events the live path would not have removed stay: messages, targets a
/// deletion has no authority over, and events that are already deleted.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn script_leaves_events_a_deletion_does_not_apply_to() {
    let f = Fixture::new("removal_keep").await;
    let c = f.community().await;
    c.unapplied("message", MESSAGE, 0).await;
    let reaction = |name| event(name, REACTION, "author").naming(&["message"]);
    for name in ["plain", "second tag", "elsewhere", "revived", "gone"] {
        c.insert(reaction(name).at(10)).await;
    }
    c.insert(reaction("arrived later").at(50)).await;
    // Ingest never checked this signer against a target it had not seen.
    c.insert(
        event("early", STANDARD, "stranger")
            .at(20)
            .naming(&["arrived later"]),
    )
    .await;
    // Kind 9005 applies to its first `e` tag only, in its own channel.
    c.insert(
        event("two tags", GROUP, "admin")
            .at(20)
            .naming(&["message", "second tag"]),
    )
    .await;
    c.insert_in(
        Uuid::new_v4(),
        event("other channel", GROUP, "admin")
            .at(20)
            .naming(&["elsewhere"]),
    )
    .await;
    // A deletion that is itself deleted no longer hides its target.
    c.insert(
        event("withdrawn", STANDARD, "author")
            .at(20)
            .naming(&["revived"]),
    )
    .await;
    c.soft_delete("withdrawn").await;
    c.insert(
        event("applied", STANDARD, "author")
            .at(20)
            .naming(&["gone"]),
    )
    .await;
    c.soft_delete("gone").await;

    assert_eq!(f.run_script().await, 0);
    let kept = [
        "message",
        "plain",
        "second tag",
        "elsewhere",
        "revived",
        "arrived later",
    ];
    assert_eq!(c.live(&kept).await, set(&kept));
    let unchanged: bool = sqlx::query_scalar(
        "SELECT deleted_at = '2026-10-02Z' FROM events \
         WHERE community_id = $1 AND id = sha256('gone')",
    )
    .bind(c.id)
    .fetch_one(&f.pool)
    .await
    .expect("read the deleted event");
    assert!(unchanged, "an applied deletion keeps its time");
}

/// The text of a removed edit must leave search, so the message it edited is
/// queued, but only in a database whose search index is kept up to date.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn script_queues_the_edited_message_when_search_is_indexed() {
    let f = Fixture::new("removal_search").await;
    let c = f.community().await;
    c.message().await;
    c.unapplied("edit before the index", EDIT, 10).await;
    assert_eq!(f.run_script().await, 1);
    assert_eq!(f.queued().await, Vec::<bool>::new());

    // What a relay with a search index does when it starts.
    sqlx::query("SELECT nextval('search_index_version')")
        .execute(&f.pool)
        .await
        .expect("mark the index as kept up to date");
    c.unapplied("edit", EDIT, 20).await;
    c.unapplied("reaction", REACTION, 20).await;
    assert_eq!(f.run_script().await, 2);
    assert_eq!(
        f.queued().await,
        [true],
        "only the edited message is queued"
    );
}

/// The script needs nothing that migrations added after relay 0.3.0.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn script_runs_on_the_schema_of_relay_0_3_0() {
    let f = Fixture::at_relay_0_3_0("removal_0_3_0").await;
    let c = f.community().await;
    c.message().await;
    c.unapplied("edit", EDIT, 10).await;
    c.unapplied("reaction", REACTION, 10).await;
    assert_eq!(f.run_script().await, 2);
    assert_eq!(
        c.live(&["message", "edit", "reaction"]).await,
        set(&["message"])
    );
}

/// A deletion of the community that starts after the script read its rows
/// still keeps them: the script waits for its lock and reads the state again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn script_leaves_a_community_whose_deletion_started() {
    let f = Fixture::new("removal_lifecycle").await;
    let (deleting, active) = (f.community().await, f.community().await);
    deleting.unapplied("reaction", REACTION, 10).await;
    active.unapplied("reaction", REACTION, 10).await;

    let start_deletion = set_deletion_state(&f.pool, deleting.id, "quiescing");
    assert_eq!(f.run_script_during(deleting.id, start_deletion).await, 1);
    assert_eq!(deleting.live(&["reaction"]).await, set(&["reaction"]));
    assert_eq!(active.live(&["reaction"]).await, set(&[]));
}

/// A deletion that is itself deleted while the script waits no longer removes
/// its target, but another live deletion of the same target still does.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn script_leaves_the_target_of_a_deletion_withdrawn_meanwhile() {
    let f = Fixture::new("removal_withdrawn").await;
    let c = f.community().await;
    c.unapplied("kept", REACTION, 10).await;
    c.unapplied("removed", REACTION, 10).await;
    c.insert(
        event("second deletion", STANDARD, "author")
            .at(12)
            .naming(&["removed"]),
    )
    .await;

    let withdraw = async {
        c.soft_delete("deletion of kept").await;
        c.soft_delete("deletion of removed").await;
    };
    assert_eq!(f.run_script_during(c.id, withdraw).await, 1);
    assert_eq!(c.live(&["kept", "removed"]).await, set(&["kept"]));
}
