//! The group source of the mention reads: a message that tags a group the
//! person is in now (`["g", <group channel id>]`) mentions them, as a `p` tag
//! does.
//!
//! Nothing is stored per member when such a message is sent. A read resolves
//! the tag against the person's current groups, in the statement that reads
//! their `p` mentions, so a mention is counted for whoever is a member when
//! the read runs. It checks membership only, never whether the group may be
//! mentioned now: a mention already received stays when `mentionable` is
//! turned off.
//!
//! The source is bounded like the `p` one:
//!
//! - **One scan bound.** Every branch of the union stops at the same
//!   `MENTION_SCAN`, and the union stops there again, so the statement
//!   examines no more mentions than a `p`-only read does.
//! - **A time window, always.** A branch reads events that arrived after the
//!   read's floor: the retention window, or the account's start for an unread
//!   count. The `created_at` bound beside it lets Postgres prune `events`
//!   partitions: a live event's `created_at` is within
//!   [`LATE_ARRIVAL`](super::fill) of its arrival.
//! - **At most 32 groups per branch** ([`GROUPS_PER_BRANCH`]): a branch with
//!   hundreds of groups in one array changed the planner's plan to a 378 ms
//!   one in measurement. A person in more groups gets more branches, up to
//!   [`MAX_BRANCHES`]; their most recently joined groups come first, and the
//!   rest are not read.
//! - **The tag index.** Each branch tests `tags @> ANY(...)`, served by
//!   `idx_events_tags_gin`, then checks the tag's position, as every `#g`
//!   read does.
//!
//! A message that tags both the person and one of their groups is one
//! mention: the group branch leaves out events the person's `event_mentions`
//! rows already hold.

use buzz_core::CommunityId;
use sqlx::{PgConnection, Row as _};
use uuid::Uuid;

use super::fill::LATE_ARRIVAL;
use crate::Result;

/// Most groups one branch of the union names.
pub(super) const GROUPS_PER_BRANCH: usize = 32;
/// Most branches, so most statements' plans, one read adds. Past
/// `GROUPS_PER_BRANCH * MAX_BRANCHES` groups the oldest memberships are left
/// out.
pub(super) const MAX_BRANCHES: usize = 4;

/// One branch's groups, as its two bind values.
#[derive(Debug, Clone, Default)]
struct Branch {
    /// `[["g","<id>"]]` per group: the containment tests of the index probe.
    containments: Vec<serde_json::Value>,
    /// The ids, for the positional check that makes the probe exact.
    ids: Vec<String>,
}

/// The groups a person belongs to, split into branches of at most
/// [`GROUPS_PER_BRANCH`]. Empty when the group source is off, or when the
/// person is in none.
#[derive(Debug, Clone, Default)]
pub(crate) struct Groups {
    branches: Vec<Branch>,
}

impl Groups {
    /// The groups of `ids`, newest membership first, in branches.
    pub(super) fn new(ids: &[Uuid]) -> Self {
        let branches = ids
            .chunks(GROUPS_PER_BRANCH)
            .take(MAX_BRANCHES)
            .map(|chunk| Branch {
                containments: chunk
                    .iter()
                    .map(|id| serde_json::json!([["g", id.to_string()]]))
                    .collect(),
                ids: chunk.iter().map(Uuid::to_string).collect(),
            })
            .collect();
        Self { branches }
    }

    /// How many branches the statement gets: `0` leaves it as a `p`-only one.
    pub(crate) fn branches(&self) -> usize {
        self.branches.len()
    }

    /// Each branch's two bind values, for a statement built without
    /// [`Groups::bind`]: the containment tests, then the ids.
    pub(crate) fn parts(&self) -> impl Iterator<Item = (&[serde_json::Value], &[String])> {
        self.branches
            .iter()
            .map(|branch| (branch.containments.as_slice(), branch.ids.as_slice()))
    }

    /// Append the branches' bind values, two each, after a statement's own.
    pub(super) fn bind<'q>(
        &'q self,
        mut query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    ) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
        for branch in &self.branches {
            query = query.bind(&branch.containments).bind(&branch.ids);
        }
        query
    }
}

/// The groups `actor` is a current member of, most recently joined first: not
/// deleted, and with a role that can read the group (not `writer`). Whether
/// the group is mentionable, or archived, does not matter. `joined_at` is
/// when the person first joined: a rejoin keeps it, and role changes never
/// move it.
pub(crate) async fn of_reader(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8],
) -> Result<Groups> {
    let rows = sqlx::query(
        "SELECT cm.channel_id FROM channel_members cm
         JOIN channels c ON c.community_id = $1 AND c.id = cm.channel_id
            AND c.channel_type = 'group' AND c.deleted_at IS NULL
         WHERE cm.community_id = $1 AND cm.pubkey = $2 AND cm.removed_at IS NULL
            AND cm.role::text <> 'writer'
         ORDER BY cm.joined_at DESC, cm.channel_id
         LIMIT $3",
    )
    .bind(community.as_uuid())
    .bind(actor)
    .bind((GROUPS_PER_BRANCH * MAX_BRANCHES) as i64)
    .fetch_all(&mut *conn)
    .await?;
    let ids = rows
        .iter()
        .map(|row| row.try_get("channel_id"))
        .collect::<std::result::Result<Vec<Uuid>, _>>()?;
    Ok(Groups::new(&ids))
}

/// The placeholders a statement's `p` source already uses, which the group
/// branches reuse: each is the text of a `$n` or an expression over them.
pub(super) struct Source<'a> {
    /// The person's key, bytes.
    pub actor: &'a str,
    /// The person's key, lowercase hex: `event_mentions.pubkey_hex`.
    pub actor_hex: &'a str,
    /// Arrival lower bound, exclusive: the read's floor.
    pub floor: &'a str,
    /// The eligible message kinds.
    pub kinds: &'a str,
    /// A page's cursor `(arrival, event id)`: resume after it.
    pub cursor: Option<(&'a str, &'a str)>,
    /// The scan bound every branch and the union stop at.
    pub scan: &'a str,
    /// The first bind index free for the branches' values.
    pub first_free: usize,
}

impl Source<'_> {
    /// The source's rows: `(event_id, event_created_at, channel_id, root_id,
    /// received_at, read_at)`, newest first, at most [`Source::scan`] of
    /// them. `people` is the `p` source's select, which must produce those
    /// columns in that order and stop at the same bound; with no group
    /// branches it is the whole source.
    pub(super) fn union(&self, people: &str, groups: &Groups) -> String {
        if groups.branches() == 0 {
            return people.to_owned();
        }
        let branches = (0..groups.branches())
            .map(|index| format!("({})", self.branch(self.first_free + 2 * index)))
            .collect::<Vec<_>>()
            .join("\nUNION\n");
        let scan = self.scan;
        // scope-lint: manual: every branch and the p source bind community_id = $1 on each table
        format!(
            "SELECT event_id, event_created_at, channel_id, root_id, received_at, read_at FROM (
({people})
UNION
{branches}
) mentions ORDER BY received_at DESC, event_id LIMIT {scan}"
        )
    }

    /// One branch: the events that tag one of its groups, with the root and
    /// read marker the `p` source keeps on `event_mentions`. The newest
    /// `scan` of them are picked before the root and marker are looked up.
    fn branch(&self, first: usize) -> String {
        let Source {
            actor,
            actor_hex,
            floor,
            kinds,
            scan,
            ..
        } = self;
        let late = LATE_ARRIVAL;
        let containments = format!("${first}");
        let ids = format!("${}", first + 1);
        let cursor = match self.cursor {
            Some((at, id)) => format!(
                "AND e.received_at <= COALESCE({at}::timestamptz, 'infinity')
            AND ({at}::timestamptz IS NULL OR e.received_at < {at} OR e.id > {id})"
            ),
            None => String::new(),
        };
        // scope-lint: manual: events e, gcm, pm, tm and r each bind community_id = $1
        format!(
            r#"SELECT g.event_id, g.event_created_at, g.channel_id,
    CASE WHEN tm.depth >= 1 THEN tm.root_event_id END AS root_id, g.received_at, r.read_at
FROM (
    SELECT e.id AS event_id, e.created_at AS event_created_at, e.channel_id, e.received_at
    FROM events e
    WHERE e.community_id = $1
        AND e.created_at > ({floor}) - {late}
        AND e.received_at > {floor}
        AND e.kind = ANY({kinds}) AND e.channel_id IS NOT NULL
        AND e.deleted_at IS NULL AND e.pubkey <> {actor}
        AND e.tags @> ANY({containments}::jsonb[])
        AND EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) AS tag
            WHERE tag->>0 = 'g' AND tag->>1 = ANY({ids}::text[]))
        {cursor}
        AND EXISTS (SELECT 1 FROM channel_members gcm WHERE gcm.community_id = $1
            AND gcm.channel_id = e.channel_id AND gcm.pubkey = {actor}
            AND gcm.removed_at IS NULL AND gcm.role::text <> 'writer')
        AND NOT EXISTS (SELECT 1 FROM event_mentions pm WHERE pm.community_id = $1
            AND pm.pubkey_hex = {actor_hex} AND pm.event_id = e.id
            AND pm.received_at IS NOT NULL)
    ORDER BY e.received_at DESC, e.id LIMIT {scan}
) g
LEFT JOIN thread_metadata tm ON tm.community_id = $1
    AND tm.event_created_at = g.event_created_at AND tm.event_id = g.event_id
LEFT JOIN group_mention_reads r ON r.community_id = $1 AND r.actor = {actor}
    AND r.event_id = g.event_id"#
        )
    }

    /// Whether any event that tags one of the groups arrived at or after
    /// `since` (a `$n`), in a channel the person is in: the source's half of
    /// "did a mention arrive since the marker". It leaves out what the unread
    /// count would, as the `p` check does, and asks for a recount in
    /// doubt.
    pub(super) fn arrived_since(&self, since: &str, groups: &Groups) -> String {
        let Source {
            actor,
            kinds,
            first_free,
            ..
        } = self;
        let late = LATE_ARRIVAL;
        (0..groups.branches())
            .map(|index| {
                let first = first_free + 2 * index;
                let (containments, ids) = (format!("${first}"), format!("${}", first + 1));
                format!(
                    r#"EXISTS (SELECT 1 FROM events e
    JOIN channel_members gcm ON gcm.community_id = $1 AND gcm.channel_id = e.channel_id
        AND gcm.pubkey = {actor} AND gcm.removed_at IS NULL AND gcm.role::text <> 'writer'
    JOIN channels gc ON gc.community_id = $1 AND gc.id = e.channel_id AND gc.deleted_at IS NULL
        AND {legacy}
    WHERE e.community_id = $1 AND e.created_at >= {since}::timestamptz - {late}
        AND e.received_at >= {since}::timestamptz
        AND e.kind = ANY({kinds}) AND e.deleted_at IS NULL AND e.pubkey <> {actor}
        AND e.tags @> ANY({containments}::jsonb[])
        AND EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) AS tag
            WHERE tag->>0 = 'g' AND tag->>1 = ANY({ids}::text[])))"#,
                    legacy = crate::store::channel::legacy_channel_type_sql("gc.channel_type"),
                )
            })
            .collect::<Vec<_>>()
            .join("\n    OR ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A person in 70 groups gets three branches of at most 32, and in more
    /// than the cap's worth the rest are left out; none gives no branch.
    /// Mutation: lift the `take(MAX_BRANCHES)` or the chunk size → RED.
    #[test]
    fn groups_split_into_bounded_branches() {
        let ids = |n: usize| (0..n).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
        assert_eq!(Groups::new(&[]).branches(), 0);
        let groups = Groups::new(&ids(70));
        assert_eq!(
            groups
                .branches
                .iter()
                .map(|b| b.ids.len())
                .collect::<Vec<_>>(),
            vec![32, 32, 6]
        );
        let all = Groups::new(&ids(GROUPS_PER_BRANCH * MAX_BRANCHES + 50));
        assert_eq!(all.branches(), MAX_BRANCHES);
        assert!(all
            .branches
            .iter()
            .all(|b| b.ids.len() <= GROUPS_PER_BRANCH));
        let one = Groups::new(&ids(1));
        assert_eq!(
            one.branches[0].containments[0],
            serde_json::json!([["g", one.branches[0].ids[0]]])
        );
    }
}
