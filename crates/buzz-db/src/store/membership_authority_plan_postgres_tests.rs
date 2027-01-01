//! The reads that serve a channel's lists (NIP-MA) keep their indexes at a
//! realistic size: a community with thousands of channels, half of them with
//! an authority, tens of thousands of memberships and a long event history.
//! Run with `--nocapture` to see each plan.

use crate::event::{build_query_events_sql, page_limit, EventQuery};
use crate::store::membership_authority_lists_postgres_tests::Fixture;
use crate::store::recent_pass::Range;
use nostr::Keys;
use serde_json::Value;

/// The relations `plan` reads without an index, more than a thousand rows of
/// them (an empty partition is scanned for free).
fn seq_scans(plan: &Value, found: &mut Vec<String>) {
    match plan {
        Value::Object(node) => {
            if node.get("Node Type").and_then(Value::as_str) == Some("Seq Scan") {
                let number = |name: &str| node.get(name).and_then(Value::as_f64).unwrap_or(0.0);
                let read = (number("Actual Rows") + number("Rows Removed by Filter"))
                    * number("Actual Loops");
                if let Some(relation) = node.get("Relation Name").and_then(Value::as_str) {
                    if read > 1000.0 {
                        found.push(format!("{relation} ({read} rows)"));
                    }
                }
            }
            node.values().for_each(|child| seq_scans(child, found));
        }
        Value::Array(items) => items.iter().for_each(|child| seq_scans(child, found)),
        _ => {}
    }
}

async fn explain(
    f: &Fixture,
    label: &str,
    sql: &str,
    bind: impl FnOnce(
        sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
    ) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
) -> Vec<String> {
    let sql = format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}");
    let query = bind(sqlx::query(sqlx::AssertSqlSafe(sql.as_str())));
    let row: (Value,) = sqlx::query_as_with(sqlx::AssertSqlSafe(sql.as_str()), {
        use sqlx::Execute;
        let mut query = query;
        query
            .take_arguments()
            .expect("arguments")
            .unwrap_or_default()
    })
    .fetch_one(&f.pool)
    .await
    .unwrap_or_else(|error| panic!("{label}: {error}"));
    let plan = &row.0[0];
    eprintln!(
        "{label}: planning {} ms, execution {} ms",
        plan["Planning Time"], plan["Execution Time"]
    );
    eprintln!(
        "{}",
        serde_json::to_string_pretty(&plan["Plan"]).expect("plan")
    );
    let mut scans = Vec::new();
    seq_scans(plan, &mut scans);
    scans
}

/// Seed the community: 4000 channels (2000 with an authority and its list, 500
/// of those with a handoff list too), ten members each, 60000 other events.
/// The reader is the authority of 5 channels, a removed member of 100, a named
/// writer of 30 and an active member of 150.
async fn seed(f: &Fixture) -> Keys {
    let reader = Keys::generate();
    let community = f.community.as_uuid();
    let key = |n: &str| format!("decode(md5({n}) || md5(reverse({n})), 'hex')");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO channels (community_id, id, name, created_by, visibility, membership_authority) \
         SELECT $1, md5(n::text)::uuid, 'c' || n, {k}, 'private', \
                CASE WHEN n % 2 = 0 THEN {authority} END \
         FROM generate_series(1, 4000) n",
        k = key("'creator' || n"),
        authority = key("'authority' || n"),
    )))
    .bind(community)
    .execute(&f.pool)
    .await
    .expect("channels");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
         SELECT $1, md5(n::text)::uuid, {member}, 'member' \
         FROM generate_series(1, 4000) n, generate_series(1, 10) i",
        member = key("n || ':' || i"),
    )))
    .bind(community)
    .execute(&f.pool)
    .await
    .expect("members");
    // The reader's rows, over the authority channels (even n).
    let reader_bytes = reader.public_key().to_bytes().to_vec();
    for (lo, hi, role, removed) in [
        (2, 300, "member", false),
        (302, 500, "member", true),
        (502, 560, "writer", false),
    ] {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role, removed_at) \
             SELECT $1, md5(n::text)::uuid, $2, $3::member_role, \
                    CASE WHEN $4 THEN now() END \
             FROM generate_series($5, $6, 2) n",
        )
        .bind(community)
        .bind(&reader_bytes)
        .bind(role)
        .bind(removed)
        .bind(lo)
        .bind(hi)
        .execute(&f.pool)
        .await
        .expect("reader rows");
    }
    sqlx::query(
        "UPDATE channels SET membership_authority = $2 \
         WHERE community_id = $1 AND id IN (SELECT md5(n::text)::uuid FROM generate_series(1000, 1008, 2) n)",
    )
    .bind(community)
    .bind(&reader_bytes)
    .execute(&f.pool)
    .await
    .expect("reader authority");
    // One current list per authority channel, signed by its authority.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id, d_tag) \
         SELECT $1, {id}, c.membership_authority, now(), 39002, '[]'::jsonb, '', '\\x00'::bytea, c.id, c.id::text \
         FROM channels c WHERE c.community_id = $1 AND c.membership_authority IS NOT NULL",
        id = "decode(md5(c.id::text || 'list') || md5(c.id::text || 'tail'), 'hex')",
    )))
    .bind(community)
    .execute(&f.pool)
    .await
    .expect("lists");
    sqlx::query(
        "INSERT INTO membership_authority_lists (community_id, channel_id, list_id, seq, created_at, members, removed, blocked) \
         SELECT $1, e.channel_id, e.id, 1, e.created_at, \
                ARRAY(SELECT m.pubkey FROM channel_members m WHERE m.community_id = $1 AND m.channel_id = e.channel_id), \
                '{}', '{}' \
         FROM events e WHERE e.community_id = $1 AND e.kind = 39002",
    )
    .bind(community)
    .execute(&f.pool)
    .await
    .expect("list rows");
    // A handoff list in a quarter of them, naming the reader in some.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id, d_tag) \
         SELECT $1, {id}, {old}, now(), 39002, '[]'::jsonb, '', '\\x00'::bytea, c.id, c.id::text \
         FROM channels c WHERE c.community_id = $1 AND c.membership_authority IS NOT NULL \
           AND c.name ~ '[0-9]*[02468][05]$' AND c.membership_authority <> $2",
        id = "decode(md5(c.id::text || 'handoff') || md5(c.id::text || 'tail'), 'hex')",
        old = key("c.name || 'old'"),
    )))
    .bind(community)
    .bind(&reader_bytes)
    .execute(&f.pool)
    .await
    .expect("handoff lists");
    sqlx::query(
        "INSERT INTO membership_authority_lists (community_id, channel_id, list_id, seq, created_at, members, removed, blocked, handoff) \
         SELECT $1, e.channel_id, e.id, 2, e.created_at, ARRAY[$2::bytea], '{}', '{}', TRUE \
         FROM events e WHERE e.community_id = $1 AND e.kind = 39002 \
           AND NOT EXISTS (SELECT 1 FROM membership_authority_lists l WHERE l.community_id = $1 \
                           AND l.channel_id = e.channel_id AND l.list_id = e.id)",
    )
    .bind(community)
    .bind(&reader_bytes)
    .execute(&f.pool)
    .await
    .expect("handoff rows");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id) \
         SELECT $1, {id}, {author}, now(), 9, '[]'::jsonb, 'x', '\\x00'::bytea, md5((n % 4000 + 1)::text)::uuid \
         FROM generate_series(1, 60000) n",
        id = key("'event' || n"),
        author = key("'author' || n % 500"),
    )))
    .bind(community)
    .execute(&f.pool)
    .await
    .expect("history");
    sqlx::raw_sql(
        "ANALYZE channels; ANALYZE channel_members; ANALYZE events; ANALYZE membership_authority_lists",
    )
    .execute(&f.pool)
    .await
    .expect("analyze");
    reader
}

/// The lookups behind a list read, over the seeded community, scan no table
/// without an index: the up-front set of lists a user reads outside its
/// channels, the request-read channels, and the event reads that serve a
/// channel's lists by `#d`, by author and for a `#p` read.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_list_reads_keep_their_indexes() {
    let f = Fixture::new().await;
    let reader = seed(&f).await;
    let reader_bytes = reader.public_key().to_bytes().to_vec();
    let reader_hex = reader.public_key().to_hex();
    let community = f.community.as_uuid();

    let reads =
        f.db.member_list_grants(crate::Scope::User(f.community, reader.public_key()))
            .await
            .expect("reads");
    let channels: Vec<uuid::Uuid> = reads.iter().map(|grant| grant.channel).collect();
    eprintln!(
        "reader reads {} lists in {} channels",
        reads.len(),
        channels.len()
    );
    assert!(!reads.is_empty());

    let scans = explain(
        &f,
        "member_list_reads",
        crate::membership_authority::MEMBER_LIST_GRANTS_SQL,
        |q| q.bind(community).bind(reader_bytes.clone()),
    )
    .await;
    assert!(
        !scans
            .iter()
            .any(|relation| relation.starts_with("events") || relation == "channel_members"),
        "member_list_reads scans {scans:?}"
    );

    let scans = explain(
        &f,
        "request_read_channels",
        crate::membership_authority_requests::REQUEST_READ_CHANNELS_SQL,
        |q| {
            q.bind(community)
                .bind(reader_bytes.clone())
                .bind(reader_hex.clone())
        },
    )
    .await;
    // The channels of the second half are reached from the reader's own
    // requests and decisions by primary key, never by a scan of the
    // community's channels (a decision outlives its request, so no channel-wide
    // test narrows them first).
    assert!(
        !scans.iter().any(|relation| relation.starts_with("events")
            || relation == "channel_members"
            || relation == "channels"),
        "request_read_channels scans {scans:?}"
    );

    // The event reads: a channel's lists by `#d`, for a reader of several
    // channels, with the grant of what it reads outside them.
    let some: Vec<uuid::Uuid> = channels.iter().copied().take(3).collect();
    let relay = Keys::generate().public_key().to_bytes().to_vec();
    let mut by_d = EventQuery::for_community(f.community);
    by_d.kinds = Some(vec![39002]);
    by_d.pubkey = Some(relay.clone());
    by_d.authority_lists = true;
    by_d.d_tags = Some(some.iter().map(ToString::to_string).collect());
    by_d.channel_ids = Some(some.clone());
    by_d.channel_ids_include_global = false;
    by_d.reader = Some(reader_bytes.clone());
    by_d.member_list_grants = reads.clone();
    let mut unnamed = by_d.clone();
    unnamed.d_tags = None;
    unnamed.channel_ids = Some(channels.iter().copied().take(150).collect());
    for (label, q) in [("by #d", by_d), ("without #d", unnamed)] {
        let mut qb = build_query_events_sql(&q, Range::All, page_limit(&q));
        let sql = qb.sql().as_str().to_owned();
        let mut query = qb.build();
        let args = {
            use sqlx::Execute;
            query
                .take_arguments()
                .expect("arguments")
                .unwrap_or_default()
        };
        let sql = format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}");
        let row: (Value,) = sqlx::query_as_with(sqlx::AssertSqlSafe(sql.as_str()), args)
            .fetch_one(&f.pool)
            .await
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        let plan = &row.0[0];
        eprintln!(
            "{label}: planning {} ms, execution {} ms",
            plan["Planning Time"], plan["Execution Time"]
        );
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&plan["Plan"]).expect("plan")
        );
        let mut scans = Vec::new();
        seq_scans(plan, &mut scans);
        assert!(
            !scans.iter().any(|relation| relation.starts_with("events")),
            "{label} scans {scans:?}"
        );
    }
}
