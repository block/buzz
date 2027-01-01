//! Classify repository events and authorize them against the current binding.
//!
//! The shared predicate reads only authoritative database state. It is used
//! before historical/search paging and aggregation, and for live delivery.

use buzz_core::{CommunityId, StoredEvent};
use chrono::{DateTime, Utc};
use sqlx::{Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::{CommunityTx, Db, Result};

#[path = "git_visibility_trace.rs"]
pub(crate) mod trace;
pub use trace::{set_enabled as set_trace_enabled, TraceSeam};

/// The persisted NIP-34 kinds that can expose repository metadata.
const NIP34_KINDS: [i32; 10] = {
    use buzz_core::kind::*;
    [
        KIND_GIT_REPO_ANNOUNCEMENT as i32,
        KIND_GIT_REPO_STATE as i32,
        KIND_GIT_PATCH as i32,
        KIND_GIT_PULL_REQUEST as i32,
        KIND_GIT_PR_UPDATE as i32,
        KIND_GIT_ISSUE as i32,
        KIND_GIT_STATUS_OPEN as i32,
        KIND_GIT_STATUS_MERGED as i32,
        KIND_GIT_STATUS_CLOSED as i32,
        KIND_GIT_STATUS_DRAFT as i32,
    ]
};

// Only address/ancestry tags with these protocol meanings establish a
// discussion. Other kinds may mention a repository (e.g. project membership)
// without being part of its discussion.
const DISCUSSION_KINDS: [i32; 4] = {
    use buzz_core::kind::*;
    [
        KIND_TEXT_NOTE as i32,
        KIND_COMMENT as i32,
        KIND_DELETION as i32,
        KIND_REACTION as i32,
    ]
};

/// Whether a kind can carry repository metadata or discussion.
pub fn can_carry_repo_scope(kind: i32) -> bool {
    NIP34_KINDS.contains(&kind) || DISCUSSION_KINDS.contains(&kind)
}

pub(crate) fn scope_kinds() -> Vec<i32> {
    NIP34_KINDS.into_iter().chain(DISCUSSION_KINDS).collect()
}

/// A replica can serve non-scope kinds and rows stamped ordinary at insert.
/// Any other stamp needs current audience resolution on the writer.
// scope-lint: manual: tests kind and stamp on the caller's community-filtered event row; reads no tables
pub(crate) fn push_replica_probe(q: &mut QueryBuilder<Postgres>, event: &str) {
    q.push(format!("{event}.kind = ANY("))
        .push_bind(scope_kinds())
        .push(format!(
            ") AND ({event}.repo_coordinate IS NULL OR {event}.repo_coordinate <> '')"
        ));
}

// scope-lint: manual: projects the probe on the caller's community-filtered event row; reads no tables
pub(crate) fn push_replica_projection(q: &mut QueryBuilder<Postgres>, event: &str) {
    q.push(", ");
    push_replica_probe(q, event);
    q.push(" AS needs_repo_audience");
}

pub(crate) fn replica_page_needs_writer(rows: &[sqlx::postgres::PgRow]) -> Result<bool> {
    for row in rows {
        if row.try_get::<bool, _>("needs_repo_audience")? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Initial stamp for a new event. Repository candidates are classified by
/// the post-insert hook in the same transaction.
pub(crate) fn initial_coordinate(kind: i32) -> Option<&'static str> {
    (!can_carry_repo_scope(kind)).then_some("")
}

/// Whether the signed event has a shape that needs an audience lookup.
pub fn needs_audience_lookup(event: &nostr::Event) -> bool {
    let kind = i32::from(event.kind.as_u16());
    NIP34_KINDS.contains(&kind)
        || (DISCUSSION_KINDS.contains(&kind)
            && event.tags.iter().any(|tag| {
                let parts = tag.as_slice();
                match parts.first().map(String::as_str) {
                    Some("e" | "E") => true,
                    Some("k" | "K") if kind == buzz_core::kind::KIND_COMMENT as i32 => true,
                    Some("a" | "A") => parts.get(1).is_some_and(|value| {
                        matches!(value.split(':').next(), Some("30617" | "30618"))
                    }),
                    _ => false,
                }
            }))
}

/// Credential used to determine the repository discussion audience on this relay.
#[derive(Clone, Debug)]
pub struct Reader {
    /// The authenticated reader.
    pub pubkey: [u8; 32],
    /// Private channels permitted by the credential, if it is restricted.
    pub channel_ids: Option<Vec<Uuid>>,
}

/// A connection and its authenticated credential for live delivery.
pub struct Recipient {
    /// Connection ID.
    pub id: Uuid,
    /// Authenticated key.
    pub pubkey: [u8; 32],
    /// Credential's channel bound, if restricted.
    pub channel_ids: Option<Vec<Uuid>>,
}

/// Whether a query can return repository metadata or discussion.
pub fn can_match(kinds: Option<&[i32]>) -> bool {
    kinds.is_none_or(|kinds| kinds.is_empty() || kinds.iter().copied().any(can_carry_repo_scope))
}

// scope-lint: manual: correlated subqueries on the caller's {event} row, each joined on its community_id
pub(crate) fn push_filter(q: &mut QueryBuilder<Postgres>, event: &str, reader: &Reader) {
    q.push(format!(" AND (CASE WHEN {event}.kind = ANY("))
        .push_bind(scope_kinds())
        .push(") THEN ");
    q.push("(SELECT scope.coordinate IS NOT NULL AND NOT EXISTS (SELECT 1 FROM (");
    push_required_channels(q, event);
    q.push(") AS required WHERE ");
    if let Some(channels) = &reader.channel_ids {
        q.push("NOT COALESCE(required.channel_id = ANY(")
            .push_bind(channels.clone())
            .push("), FALSE) OR ");
    }
    push_missing_membership(q, event, Some(&reader.pubkey));
    q.push(") FROM LATERAL (SELECT ");
    push_effective_coordinate(q, event);
    q.push(" AS coordinate OFFSET 0) AS scope) ELSE TRUE END)");
}

// scope-lint: manual: the stored and derived values use the caller's event row and its community_id
fn push_effective_coordinate(q: &mut QueryBuilder<Postgres>, event: &str) {
    q.push(format!("CASE WHEN {event}.repo_coordinate IS NULL THEN "));
    push_resolve_coordinate(q, event);
    q.push(format!(
        " WHEN {event}.repo_coordinate = ''
             OR {event}.repo_coordinate ~ '^30617:[0-9a-f]{{64}}:[^:]+$|^30618:[^:]+$'
           THEN {event}.repo_coordinate END"
    ));
}

const MAX_ANCESTRY_NODES: i32 = 128;

// The signed links the ancestry walk follows: a tag name, the kinds that
// link through it, and whether only thread markers count. The SQL walk and
// the conformance trace both read this one table.
const PARENT_LINKS: [(&str, &[i32], bool); 4] = [
    (
        "e",
        &[1, 1617, 1618, 1619, 1621, 1630, 1631, 1632, 1633],
        true,
    ),
    ("e", &[5, 7, 1111], false),
    ("E", &[1111, 1619], false),
    ("q", &[1631], false),
];
const THREAD_MARKERS: [&str; 3] = ["", "root", "reply"];

fn parent_link_sql(source: &str) -> String {
    let markers = THREAD_MARKERS.map(|m| format!("'{m}'")).join(", ");
    PARENT_LINKS
        .iter()
        .map(|(tag, kinds, marked)| {
            let kinds = kinds
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let marker = if *marked {
                format!(" AND COALESCE(link.tag->>3, '') IN ({markers})")
            } else {
                String::new()
            };
            format!("({source}.kind IN ({kinds}) AND link.tag->>0 = '{tag}'{marker})")
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Whether the ancestry walk follows this signed tag of an event of `kind`.
fn is_parent_link(kind: i32, tag: &serde_json::Value) -> bool {
    PARENT_LINKS.iter().any(|(name, kinds, marked)| {
        tag[0] == *name
            && kinds.contains(&kind)
            && (!marked
                || match &tag[3] {
                    serde_json::Value::Null => true,
                    serde_json::Value::String(m) => THREAD_MARKERS.contains(&m.as_str()),
                    _ => false,
                })
    })
}

// A stored classification survives erasure of tags or earlier parents. Keep
// the incoming edge (root/reply checks) and direct issue tags (assignments),
// but never follow links or recompute the coordinate of a stamped ancestor.
// UNION deduplicates shared ancestors across paths before applying the budget.
// scope-lint: manual: every ancestry lookup joins on {event}.community_id
fn push_resolve_coordinate(q: &mut QueryBuilder<Postgres>, event: &str) {
    let probe_limit = MAX_ANCESTRY_NODES + 1;
    let parent_ids = |source: &str| {
        format!(
            "SELECT DISTINCT CASE WHEN link.tag->>1 ~ '^[0-9a-fA-F]{{64}}$'
                        THEN decode(link.tag->>1, 'hex') END AS id
             FROM jsonb_array_elements({source}.tags) AS link(tag)
             WHERE {source}.stamp IS NULL AND ({})
             LIMIT {probe_limit}",
            parent_link_sql(source)
        )
    };
    let ancestry_parents = parent_ids("ancestor");
    let node_parents = parent_ids("source");
    q.push(format!(
        "(WITH RECURSIVE ancestry(id, kind, tags, d_tag, pubkey, stamp) AS (
            SELECT {event}.id, {event}.kind, {event}.tags, {event}.d_tag, {event}.pubkey, NULL::text
            UNION
            SELECT parent.id, parent.kind, parent.tags, parent.d_tag, parent.pubkey, parent.repo_coordinate
            FROM ancestry ancestor
            CROSS JOIN LATERAL ({ancestry_parents}) edge
            LEFT JOIN LATERAL (
                SELECT parent.id, parent.kind, parent.tags, parent.d_tag, parent.pubkey, parent.repo_coordinate
                FROM events parent
                WHERE parent.community_id = {event}.community_id AND parent.id = edge.id
                ORDER BY parent.created_at DESC LIMIT 1
            ) parent ON TRUE
        ),
        nodes AS MATERIALIZED (SELECT * FROM ancestry LIMIT {probe_limit}),
        edges AS MATERIALIZED (
            SELECT source.id AS child, edge.id AS parent
            FROM nodes source
            CROSS JOIN LATERAL ({node_parents}) edge
        ),
        -- Preserve fail-closed behavior for cycles in historical data.
        -- Distinct pairs bound this check to the square of the node budget.
        reach(child, parent) AS (
            SELECT child, parent FROM edges
            UNION
            SELECT reach.child, edges.parent FROM reach JOIN edges ON edges.child = reach.parent
        ),
        refs AS (
            SELECT source.id, source.stamp,
                   regexp_match(ref.tag->>1, '^(3061[78]):([0-9a-fA-F]{{64}}):([^:]+)$') AS parts
            FROM nodes source
            CROSS JOIN LATERAL jsonb_array_elements(source.tags) AS ref(tag)
            WHERE source.kind = ANY("
    ));
    q.push_bind(scope_kinds());
    q.push(
        ") AND source.kind NOT IN (30617, 30618)
              AND (ref.tag->>0 = 'a' OR (ref.tag->>0 = 'A' AND source.kind = 1111))
              AND split_part(ref.tag->>1, ':', 1) IN ('30617', '30618')
        ),
        coordinates AS (
            -- Ref-state is addressed by registry name, as its own stamp is.
            SELECT id, CASE parts[1] WHEN '30617' THEN '30617:' || lower(parts[2]) || ':' || parts[3]
                                     WHEN '30618' THEN '30618:' || parts[3]
                   END AS value FROM refs WHERE stamp IS NULL
            UNION ALL
            SELECT id, CASE WHEN stamp ~ '^(30617:[0-9a-f]{64}:|30618:)[^:]+$' THEN stamp END
            FROM nodes WHERE stamp <> ''
            UNION ALL
            SELECT id, CASE WHEN d_tag <> '' AND d_tag NOT LIKE '%:%' THEN
                       CASE kind WHEN 30617 THEN '30617:' || encode(pubkey, 'hex') || ':' || d_tag
                                 ELSE '30618:' || d_tag END
                   END
            FROM nodes WHERE stamp IS NULL AND kind IN (30617, 30618)
        ),
        conflicting_thread_roots AS (
            SELECT 1 FROM nodes note
            JOIN edges root ON root.child = note.id
            JOIN edges reply ON reply.child = note.id AND reply.parent <> root.parent
            WHERE note.kind = 1
              AND EXISTS (
                SELECT 1 FROM jsonb_array_elements(note.tags) AS marker(tag)
                WHERE marker.tag->>0 = 'e' AND marker.tag->>3 = 'root'
                  AND lower(marker.tag->>1) = encode(root.parent, 'hex')
              )
              AND EXISTS (
                SELECT 1 FROM jsonb_array_elements(note.tags) AS marker(tag)
                WHERE marker.tag->>0 = 'e' AND marker.tag->>3 = 'reply'
                  AND lower(marker.tag->>1) = encode(reply.parent, 'hex')
              )
              AND EXISTS (
                SELECT 1 FROM coordinates coord WHERE coord.id = reply.parent
                  OR EXISTS (SELECT 1 FROM reach
                             WHERE child = reply.parent AND parent = coord.id)
              )
              AND NOT EXISTS (
                SELECT 1 FROM coordinates coord WHERE coord.id = root.parent
                  OR EXISTS (SELECT 1 FROM reach
                             WHERE child = root.parent AND parent = coord.id)
              )
        ),
        invalid_assignment AS (
            SELECT 1 FROM nodes note
            WHERE note.kind = 1 AND note.stamp IS NULL
              AND EXISTS (
                SELECT 1 FROM jsonb_array_elements(note.tags) AS label(tag)
                WHERE label.tag->>0 = 't' AND label.tag->>1 IN ('assignment', 'unassignment')
              )
              AND (
                (SELECT count(*) FROM refs WHERE refs.id = note.id) <> 1 OR
                (SELECT count(*) FROM jsonb_array_elements(note.tags) AS root(tag)
                 WHERE root.tag->>0 = 'e' AND root.tag->>3 = 'root') <> 1 OR
                NOT EXISTS (
                    SELECT 1 FROM jsonb_array_elements(note.tags) AS root(tag)
                    JOIN nodes issue ON encode(issue.id, 'hex') = lower(root.tag->>1)
                    JOIN refs ON refs.id = issue.id
                    WHERE root.tag->>0 = 'e' AND root.tag->>3 = 'root' AND issue.kind = 1621
                )
              )
        )
        SELECT CASE
            WHEN EXISTS (SELECT 1 FROM nodes WHERE kind IS NULL)
              OR EXISTS (SELECT 1 FROM nodes WHERE stamp IS NULL
                         AND pubkey = ''::bytea AND kind = ANY("
    );
    q.push_bind(scope_kinds());
    q.push(format!(
        "))
              OR (SELECT count(*) FROM nodes) > {MAX_ANCESTRY_NODES} THEN NULL
            WHEN EXISTS (SELECT 1 FROM reach WHERE child = parent)
              OR (count(value) > 0 AND EXISTS (SELECT 1 FROM invalid_assignment))
              OR (count(value) > 0 AND EXISTS (SELECT 1 FROM conflicting_thread_roots))
              OR count(*) <> count(value)
              OR count(DISTINCT value) > 1 THEN NULL
            -- A descendant's address cannot resolve a repository event or
            -- a comment that names a repository kind in its k/K hint.
            WHEN EXISTS (
                SELECT 1 FROM nodes source
                WHERE source.stamp IS NULL
                  AND (source.kind = ANY("
    ));
    q.push_bind(NIP34_KINDS.to_vec());
    q.push(
        ") OR (source.kind = 1111 AND EXISTS (
                      SELECT 1 FROM jsonb_array_elements(source.tags) AS hint(tag)
                      WHERE hint.tag->>0 IN ('k', 'K') AND hint.tag->>1 = ANY(",
    );
    q.push_bind(NIP34_KINDS.map(|kind| kind.to_string()).to_vec());
    q.push(
        "))))
                  AND NOT EXISTS (
                      SELECT 1 FROM coordinates coord WHERE coord.id = source.id
                         OR EXISTS (SELECT 1 FROM reach
                                    WHERE child = source.id AND parent = coord.id)
                  )
            ) THEN NULL
            WHEN count(value) > 0 THEN min(value)
            ELSE '' END FROM coordinates)",
    );
}

/// Stamp the audience scope after a repository candidate's insert, before
/// commit. An unresolved row remains eligible for classification on reads.
pub(crate) async fn stamp_coordinate(
    tx: &mut CommunityTx,
    event_id: &[u8],
    created_at: DateTime<Utc>,
    kind: i32,
) -> Result<()> {
    if !can_carry_repo_scope(kind) {
        trace::stage_ordinary_stamp(tx, event_id);
        return Ok(());
    }
    let community = tx.community();
    // scope-lint: manual: UPDATE constrains candidate.community_id and resolver anchors to it
    let mut q = QueryBuilder::new("UPDATE events AS candidate SET repo_coordinate = ");
    push_resolve_coordinate(&mut q, "candidate");
    q.push(" WHERE candidate.community_id = ")
        .push_bind(*community.as_uuid())
        .push(" AND candidate.id = ")
        .push_bind(event_id)
        .push(" AND candidate.created_at = ")
        .push_bind(created_at);
    if trace::enabled() {
        q.push(" RETURNING repo_coordinate, tags");
        let row = q.build().fetch_one(tx.conn()).await?;
        tx.stage_repo_trace(trace::stamp(community, event_id, kind, &row)?);
    } else {
        q.build().execute(tx.conn()).await?;
    }
    Ok(())
}

// Ref-state uses the community's registry name across signer changes.
// With a released reservation, require all retained announcement bindings.
// scope-lint: manual: every table joins on {event}.community_id
fn push_required_channels(q: &mut QueryBuilder<Postgres>, event: &str) {
    q.push("SELECT binding.channel_id FROM (");
    push_bindings(q, event);
    q.push(") binding WHERE binding.visibility IS NULL OR binding.visibility = 'private'");
}

// scope-lint: manual: every table joins on {event}.community_id
fn push_bindings(q: &mut QueryBuilder<Postgres>, event: &str) {
    q.push(format!(
        "SELECT ch.id AS channel_id, ch.visibility FROM (
            SELECT CASE WHEN scope.coordinate LIKE '30618:%' THEN substr(scope.coordinate, 7)
                        ELSE split_part(scope.coordinate, ':', 3) END AS name,
                   split_part(scope.coordinate, ':', 2) AS owner,
                   scope.coordinate LIKE '30618:%' AS by_name
            WHERE scope.coordinate <> ''
        ) coord \
        LEFT JOIN git_repo_names repo ON repo.community_id = {event}.community_id \
          AND repo.repo_id = coord.name AND (coord.by_name OR repo.owner_pubkey = coord.owner) \
        LEFT JOIN LATERAL (
          SELECT binding.tag->>1 AS channel, TRUE AS has_binding
          FROM (
            (
              SELECT announcement.tags FROM events announcement
              WHERE NOT (coord.by_name AND repo.repo_id IS NULL)
                AND announcement.community_id = {event}.community_id
                AND announcement.kind = 30617 AND announcement.d_tag = coord.name
                AND announcement.pubkey = decode(COALESCE(repo.owner_pubkey, CASE WHEN NOT coord.by_name THEN coord.owner END), 'hex')
              ORDER BY (announcement.deleted_at IS NULL) DESC, announcement.created_at DESC, announcement.id
              LIMIT 1
            )
            UNION ALL
            (
              SELECT DISTINCT ON (announcement.pubkey) announcement.tags FROM events announcement
              WHERE coord.by_name AND repo.repo_id IS NULL
                AND announcement.community_id = {event}.community_id
                AND announcement.kind = 30617 AND announcement.d_tag = coord.name
              ORDER BY announcement.pubkey, (announcement.deleted_at IS NULL) DESC,
                       announcement.created_at DESC, announcement.id
            )
          ) latest
          CROSS JOIN LATERAL (
            SELECT tag FROM jsonb_array_elements(latest.tags) WITH ORDINALITY AS tag(tag, position)
            WHERE tag->>0 = 'buzz-channel' ORDER BY position LIMIT 1
          ) binding
        ) legacy ON repo.channel_id IS NULL
        LEFT JOIN channels ch ON ch.community_id = {event}.community_id AND ch.deleted_at IS NULL \
          AND ch.id = COALESCE(repo.channel_id, CASE WHEN pg_input_is_valid(legacy.channel, 'uuid') \
             THEN legacy.channel::uuid END) \
        WHERE repo.channel_id IS NOT NULL OR legacy.has_binding"
    ));
}

// A writer may post in a channel but read nothing there, its repositories'
// metadata included.
// scope-lint: manual: channel_members joined on {event}.community_id
fn push_missing_membership(q: &mut QueryBuilder<Postgres>, event: &str, reader: Option<&[u8; 32]>) {
    q.push(format!(
        "NOT EXISTS (SELECT 1 FROM channel_members member WHERE member.community_id = {event}.community_id
           AND member.channel_id = required.channel_id AND member.removed_at IS NULL
           AND member.role::text <> 'writer' AND member.pubkey = "
    ));
    if let Some(reader) = reader {
        q.push_bind(reader.to_vec());
    } else {
        q.push("decode(recipient.pubkey, 'hex')");
    }
    q.push(")");
}

// scope-lint: manual: required and resolved are scoped CTEs, and membership joins on resolved.community_id
fn push_live_access(q: &mut QueryBuilder<Postgres>) {
    q.push(concat!(
        "resolved.coordinate IS NOT NULL AND NOT EXISTS (SELECT 1 FROM required WHERE ",
        "(recipient.channels IS NOT NULL ",
        "AND NOT COALESCE(required.channel_id = ANY(recipient.channels), FALSE)) OR ",
    ));
    push_missing_membership(q, "resolved", None);
    q.push(")");
}

impl Db {
    /// Check that the live event was stamped as ordinary at insert. A missing,
    /// unresolved, or repository-scoped row cannot feed a room workflow.
    pub async fn event_has_ordinary_repo_stamp(
        &self,
        scope: crate::Scope,
        event: &nostr::Event,
    ) -> Result<bool> {
        let (community, channel) = scope.channel_key()?;
        let seconds = i64::try_from(event.created_at.as_secs())
            .map_err(|_| crate::DbError::InvalidTimestamp(i64::MAX))?;
        let created_at = DateTime::<Utc>::from_timestamp(seconds, 0)
            .ok_or(crate::DbError::InvalidTimestamp(seconds))?;
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let row = sqlx::query(
            "SELECT 1 FROM events
             WHERE community_id = $1 AND id = $2 AND created_at = $3 AND channel_id = $4
               AND deleted_at IS NULL AND repo_coordinate = ''",
        )
        .persistent(false)
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(created_at)
        .bind(channel)
        .fetch_optional(&mut *conn)
        .await?;
        Ok(row.is_some())
    }

    /// Return the sessions in this repository event's current audience.
    pub async fn repository_event_recipients(
        &self,
        community: CommunityId,
        event: &StoredEvent,
        recipients: &[Recipient],
    ) -> Result<Vec<Uuid>> {
        if recipients.is_empty() {
            return Ok(Vec::new());
        }
        let pass = trace::enabled().then(|| trace::Pass::start(community, TraceSeam::Fanout));
        let recipients: Vec<_> = recipients
            .iter()
            .map(|recipient| {
                let mut record = serde_json::json!({
                    "id": recipient.id, "pubkey": hex::encode(recipient.pubkey), "channels": recipient.channel_ids,
                });
                if pass.is_some() {
                    record["actor"] = trace::actor(&recipient.pubkey).into();
                }
                record
            })
            .collect();
        // Read the stamp (or a legacy row) and membership on the writer, under
        // one snapshot. A Redis payload cannot supply an audience stamp.
        // scope-lint: manual: candidate binds community_id; subsequent reads join on it
        let mut q = QueryBuilder::new(
            "WITH candidate AS (SELECT community_id, id, kind, tags, d_tag, pubkey, repo_coordinate \
             FROM events WHERE community_id = ",
        );
        q.push_bind(*community.as_uuid())
            .push(" AND id = ")
            .push_bind(event.event.id.to_bytes().to_vec())
            .push(" AND created_at = to_timestamp(")
            .push_bind(event.event.created_at.as_secs() as i64)
            .push(") AND deleted_at IS NULL), resolved AS MATERIALIZED (SELECT candidate.*, ");
        push_effective_coordinate(&mut q, "candidate");
        q.push(" AS coordinate FROM candidate), required AS MATERIALIZED (SELECT channels.channel_id FROM resolved scope CROSS JOIN LATERAL (");
        push_required_channels(&mut q, "scope");
        q.push(") AS channels) SELECT recipient.id");
        if pass.is_some() {
            q.push(", (");
            push_live_access(&mut q);
            q.push(") AS repo_allowed, ");
            trace::push_observation(&mut q, "resolved", None);
            q.push(" AS repo_observation");
        }
        q.push(" FROM resolved CROSS JOIN jsonb_to_recordset(");
        q.push_bind(sqlx::types::Json(recipients));
        q.push(") AS recipient(id uuid, pubkey text, channels uuid[], actor text)");
        if pass.is_none() {
            q.push(" WHERE ");
            push_live_access(&mut q);
        }
        let conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(conn, None).await?;
        sqlx::query(crate::event::TIGHTEN_STATEMENT_TIMEOUT_SQL)
            .bind(crate::event::READ_STATEMENT_TIMEOUT)
            .bind(true)
            .execute(&mut *tx)
            .await?;
        let allowed = if let Some(pass) = pass {
            let rows = q.build().fetch_all(&mut *tx).await?;
            let candidates = rows.len();
            let mut allowed = Vec::new();
            for row in rows {
                let conn = row.try_get("id")?;
                let permitted = row.try_get("repo_allowed")?;
                pass.observe(row.try_get("repo_observation")?, Some(conn), permitted);
                if permitted {
                    allowed.push(conn);
                }
            }
            pass.finish(candidates);
            allowed
        } else {
            q.build_query_scalar().fetch_all(&mut *tx).await?
        };
        tx.commit().await?;
        Ok(allowed)
    }
}

#[cfg(test)]
#[path = "git_visibility_postgres_tests.rs"]
mod postgres_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn visibility_sql() -> String {
        let mut query = QueryBuilder::new("SELECT ");
        push_filter(
            &mut query,
            "candidate",
            &Reader {
                pubkey: [0; 32],
                channel_ids: None,
            },
        );
        query.sql().as_str().to_owned()
    }

    #[test]
    fn required_channels_checks_bounded_ancestry() {
        let sql = visibility_sql();
        assert!(sql.contains("WITH RECURSIVE ancestry"));
        assert!(sql.contains("FROM nodes WHERE kind IS NULL"));
        assert!(sql.contains("UNION\n            SELECT parent.id"));
        assert!(sql.contains(&format!(
            "SELECT * FROM ancestry LIMIT {}",
            MAX_ANCESTRY_NODES + 1
        )));
    }

    #[test]
    fn ref_state_uses_repository_name_without_the_current_relay_key() {
        assert!(visibility_sql().contains("scope.coordinate LIKE '30618:%' AS by_name"));
    }
}
