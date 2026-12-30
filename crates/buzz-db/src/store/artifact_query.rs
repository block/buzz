//! Permission-scoped NIP-AR queries. Predicates precede pagination and counts.
use crate::{Db, Result, Scope};
use buzz_core::{
    artifact::{ArtifactQuery, ArtifactView},
    CommunityId, StoredEvent,
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{pool::PoolConnection, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

// scope-lint: manual: a prefix; every caller pushes predicates(), which filter on community_id
const EVENT_COLUMNS: &str =
    "SELECT e.id,e.pubkey,e.created_at,e.kind,e.tags,e.content,e.sig,e.received_at,e.channel_id FROM events e ";

// A page or count is a short read that cannot amortize LLVM compilation: a
// large plan cost turns on JIT, which can compile for most of the deadline
// before the plan reads a row.
pub(super) const QUERY_SETTINGS_SQL: &str =
    "SET LOCAL statement_timeout = '2s'; SET LOCAL jit = off";

/// A relay-asserted summary of one accepted revision.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactSummary {
    artifact_id: Uuid,
    channel_id: Uuid,
    artifact_type: String,
    revision: String,
    editor: String,
    created_at: i64,
    deleted: bool,
    title: Option<String>,
    preview: Option<String>,
    previous_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
}

// scope-lint: manual: appends artifact_heads JOINs on a.community_id = e.community_id; push_scope binds e.community_id
/// Own the visibility and tag rules for artifact queries and current-ID
/// reads: the `query.view` join, then `push_scope` with the channels `#h`
/// names.
pub(super) fn predicates(
    qb: &mut QueryBuilder<Postgres>,
    community: CommunityId,
    reader: &[u8],
    query: &ArtifactQuery,
) {
    match query.view {
        ArtifactView::Current => {
            qb.push("JOIN artifact_heads a ON a.community_id=e.community_id AND a.event_id=e.id AND NOT a.deleted ");
        }
        ArtifactView::Head => {
            qb.push("JOIN artifact_heads a ON a.community_id=e.community_id AND a.event_id=e.id ");
        }
        ArtifactView::History => {
            push_scope(
                qb,
                community,
                reader,
                &query.tags,
                named_channels(&query.tags),
            );
            return;
        }
    }
    push_scope(
        qb,
        community,
        reader,
        &without_type(&query.tags),
        named_channels(&query.tags),
    );
    push_head_types(qb, &query.tags);
    for (_, values) in query.tags.iter().filter(|(name, _)| name == "d") {
        qb.push(" AND a.artifact_id=ANY(")
            .push_bind(
                values
                    .iter()
                    .filter_map(|id| id.parse::<Uuid>().ok())
                    .collect::<Vec<_>>(),
            )
            .push(")");
    }
}

// scope-lint: manual: pushes tests on the joined head after push_scope(), which binds e.community_id
/// Test `#type` on the joined `artifact_heads a`, in place of the event-tag
/// test that [`without_type`] leaves out. The type is immutable and is the
/// head event's one `type` tag, so the result is the same, but the planner
/// can then start from the matching heads. A tag test would make it read
/// every revision of that type, so the cost would grow with edits.
fn push_head_types(qb: &mut QueryBuilder<Postgres>, tags: &[(String, Vec<String>)]) {
    for (_, values) in tags.iter().filter(|(name, _)| name == "type") {
        qb.push(" AND a.artifact_type=ANY(")
            .push_bind(values.clone())
            .push(")");
    }
}

/// `tags` without `#type`, for a query that calls [`push_head_types`].
fn without_type(tags: &[(String, Vec<String>)]) -> Vec<(String, Vec<String>)> {
    tags.iter()
        .filter(|(name, _)| name != "type")
        .cloned()
        .collect()
}

// scope-lint: manual: pushes WHERE e.community_id = <bound community>; channels and channel_members join on community_id
/// Append the reader's permission scope and the exact tag predicates. A
/// system channel, or an unlisted open channel the reader is not a member
/// of, is readable only when `named_channels` names it (NIP-CL). This is the
/// one copy of the current-state access rule.
fn push_scope(
    qb: &mut QueryBuilder<Postgres>,
    community: CommunityId,
    reader: &[u8],
    tags: &[(String, Vec<String>)],
    named_channels: Vec<Uuid>,
) {
    // The explicit kind lets the community/kind index exclude chat before
    // the join, even for an unfiltered current-state page.
    qb.push("WHERE e.community_id=").push_bind(community.as_uuid()).push(" AND e.kind=45010 AND e.deleted_at IS NULL AND EXISTS (SELECT 1 FROM channels c WHERE c.community_id=e.community_id AND c.id=e.channel_id AND c.deleted_at IS NULL AND (")
        .push(crate::store::channel::legacy_channel_type_sql("c.channel_type"))
        .push(" OR c.id=ANY(")
        .push_bind(named_channels.clone())
        .push(")) AND ((c.visibility='open' AND (NOT c.unlisted OR c.id=ANY(")
        .push_bind(named_channels)
        .push("))) OR EXISTS (SELECT 1 FROM channel_members m WHERE m.community_id=c.community_id AND m.channel_id=c.id AND m.pubkey=")
        .push_bind(reader.to_vec()).push(" AND m.removed_at IS NULL AND m.role::text <> 'writer')))");
    tag_predicates(qb, tags);
}

// scope-lint: manual: pushes tag tests on e.tags only; reads no table
/// Apply exact artifact tag predicates after access is resolved.
fn tag_predicates(qb: &mut QueryBuilder<Postgres>, tags: &[(String, Vec<String>)]) {
    for (name, values) in tags {
        // GIN-usable necessary prefilter; retain the positional recheck
        // because JSON array containment alone also matches swapped values.
        qb.push(" AND (");
        for (index, value) in values.iter().enumerate() {
            if index != 0 {
                qb.push(" OR ");
            }
            qb.push("e.tags @> ")
                .push_bind(serde_json::json!([[name, value]]));
        }
        qb.push(")");
        qb.push(" AND EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) tag WHERE tag->>0=")
            .push_bind(name)
            .push(" AND tag->>1=ANY(")
            .push_bind(values)
            .push("))");
    }
}

// scope-lint: manual: pushes a jsonb_array_elements subquery on e.tags; reads no table
fn push_artifact_tag_value(qb: &mut QueryBuilder<Postgres>, name: &'static str) {
    qb.push("(SELECT tag->>1 FROM jsonb_array_elements(e.tags) tag WHERE tag->>0=")
        .push_bind(name)
        .push(" LIMIT 1)");
}

/// Channel UUIDs named by `#h`; malformed values name no channel.
fn named_channels(tags: &[(String, Vec<String>)]) -> Vec<Uuid> {
    tags.iter()
        .filter(|(name, _)| name == "h")
        .flat_map(|(_, values)| values.iter().filter_map(|value| value.parse().ok()))
        .collect()
}

// scope-lint: manual: predicates() -> push_scope() starts WHERE e.community_id = bind
/// The page statement [`Db::query_artifacts`] runs.
pub(super) fn push_page_query(
    qb: &mut QueryBuilder<Postgres>,
    community: CommunityId,
    reader: &[u8],
    query: &ArtifactQuery,
) {
    qb.push(EVENT_COLUMNS);
    predicates(qb, community, reader, query);
    qb.push(" ORDER BY e.received_at DESC,e.id ASC LIMIT ")
        .push_bind(query.limit)
        .push(" OFFSET ")
        .push_bind(query.offset);
}

fn rows_to_events(rows: Vec<sqlx::postgres::PgRow>) -> Result<Vec<StoredEvent>> {
    let mut events = vec![];
    for row in rows {
        if let Some(event) = crate::event::row_to_stored_event(row)? {
            events.push(event);
        }
    }
    Ok(events)
}

/// Read-only: a plain writer-pool connection, labeled as the history read it
/// is, so it neither takes community admission nor counts as an event write.
/// The writer is always at least as fresh as every accepted change.
async fn read_connection(db: &Db) -> Result<PoolConnection<Postgres>> {
    crate::observability::acquire_writer(
        &db.pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await
    .map_err(Into::into)
}

/// Why a sync snapshot did not open.
#[derive(Debug, PartialEq, Eq)]
pub enum SnapshotDenied {
    /// The reader cannot read a named channel, or it does not exist.
    Restricted,
}

/// One read-only `REPEATABLE READ` snapshot of a sync's current heads, read
/// in keyset pages ordered by artifact identity. Every page sees the same
/// database snapshot, so the pages together are one consistent cut.
pub struct ArtifactSnapshot {
    tx: Transaction<'static, Postgres>,
    community: CommunityId,
    reader: Vec<u8>,
    channels: Vec<Uuid>,
    after: Option<Uuid>,
    done: bool,
}

impl ArtifactSnapshot {
    /// Read the next page of at most `page` heads that match `tags`, ordered
    /// by `d`. Returns an empty page once the set is exhausted.
    pub async fn next_page(
        &mut self,
        tags: &[(String, Vec<String>)],
        page: i64,
    ) -> Result<Vec<StoredEvent>> {
        if self.done {
            return Ok(vec![]);
        }
        // scope-lint: manual: push_scope() starts WHERE e.community_id = bind; join on community_id
        let mut qb = QueryBuilder::<Postgres>::new(
            "SELECT e.id,e.pubkey,e.created_at,e.kind,e.tags,e.content,e.sig,e.received_at,e.channel_id,a.artifact_id FROM events e ",
        );
        qb.push("JOIN artifact_heads a ON a.community_id=e.community_id AND a.event_id=e.id AND NOT a.deleted ");
        push_scope(
            &mut qb,
            self.community,
            &self.reader,
            &without_type(tags),
            self.channels.clone(),
        );
        push_head_types(&mut qb, tags);
        if let Some(after) = self.after {
            qb.push(" AND a.artifact_id>").push_bind(after);
        }
        qb.push(" ORDER BY a.artifact_id LIMIT ").push_bind(page);
        let rows = qb.build().fetch_all(&mut *self.tx).await?;
        self.done = (rows.len() as i64) < page;
        if let Some(last) = rows.last() {
            self.after = Some(sqlx::Row::try_get(last, "artifact_id")?);
        }
        rows_to_events(rows)
    }

    /// End the snapshot. Dropping it rolls the read-only transaction back.
    pub async fn finish(self) -> Result<()> {
        self.tx.commit().await?;
        Ok(())
    }
}

impl Db {
    /// Read compact revisions using the same channel and tag predicates as
    /// event reads. The optional body match is scoped to named artifacts.
    pub async fn query_artifact_summaries(
        &self,
        community: CommunityId,
        reader: &[u8],
        query: &ArtifactQuery,
        body_contains: Option<&str>,
        before: Option<(DateTime<Utc>, Vec<u8>)>,
    ) -> Result<Vec<ArtifactSummary>> {
        let connection = read_connection(self).await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        sqlx::query("SET LOCAL statement_timeout='2s'")
            .execute(&mut *tx)
            .await?;
        let history = query.view == ArtifactView::History;
        // scope-lint: manual: predicates() -> push_scope() starts WHERE e.community_id = bind
        let mut qb = QueryBuilder::<Postgres>::new("SELECT ");
        if history {
            push_artifact_tag_value(&mut qb, "d");
            qb.push("::uuid AS artifact_id, e.channel_id, ");
            push_artifact_tag_value(&mut qb, "type");
            // Match the ordered envelope tag. JSONB containment ignores array order.
            qb.push(" AS artifact_type, \
                     EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) tag WHERE tag = '[\"op\", \"delete\"]'::jsonb) AS deleted, \
                     NULL::text AS preview, ");
        } else {
            // A carried-forward preview still names the earlier revision's prev.
            qb.push("a.artifact_id, a.channel_id, a.artifact_type, a.deleted, \
                     (SELECT CASE WHEN count(*)=1 THEN max( \
                         CASE WHEN jsonb_array_length(tag)=3 AND octet_length(tag->>1) BETWEEN 1 AND 512 \
                         AND tag->>2=COALESCE(");
            push_artifact_tag_value(&mut qb, "prev");
            qb.push(
                ", '') THEN tag->>1 END) END \
                     FROM jsonb_array_elements(e.tags) tag WHERE tag->>0='preview') AS preview, ",
            );
        }
        qb.push("e.received_at, e.id, e.pubkey, floor(EXTRACT(EPOCH FROM e.created_at))::bigint AS created_at, ");
        push_artifact_tag_value(&mut qb, "title");
        qb.push(" AS title, ");
        push_artifact_tag_value(&mut qb, "prev");
        qb.push(" AS previous_revision FROM events e ");
        predicates(&mut qb, community, reader, query);
        if let Some(term) = body_contains {
            qb.push(" AND NOT a.deleted AND strpos(lower(e.content), lower(")
                .push_bind(term)
                .push(")) > 0");
        }
        if let Some((received_at, id)) = before {
            qb.push(" AND (e.received_at < ")
                .push_bind(received_at)
                .push(" OR (e.received_at = ")
                .push_bind(received_at)
                .push(" AND e.id > ")
                .push_bind(id)
                .push("))");
        }
        qb.push(" ORDER BY e.received_at DESC,e.id ASC LIMIT ")
            .push_bind(query.limit)
            .push(" OFFSET ")
            .push_bind(query.offset);
        let rows = qb.build().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        rows.into_iter()
            .map(|row| {
                let revision = hex::encode(row.try_get::<Vec<u8>, _>("id")?);
                let deleted = row.try_get("deleted")?;
                let cursor = if history {
                    let received_at: DateTime<Utc> = row.try_get("received_at")?;
                    Some(format!("{}:{revision}", received_at.timestamp_micros()))
                } else {
                    None
                };
                Ok(ArtifactSummary {
                    artifact_id: row.try_get("artifact_id")?,
                    channel_id: row.try_get("channel_id")?,
                    artifact_type: row.try_get("artifact_type")?,
                    revision,
                    editor: hex::encode(row.try_get::<Vec<u8>, _>("pubkey")?),
                    created_at: row.try_get("created_at")?,
                    deleted,
                    title: row.try_get("title")?,
                    preview: row.try_get("preview")?,
                    previous_revision: row.try_get("previous_revision")?,
                    cursor,
                })
            })
            .collect()
    }

    /// Execute a bounded query against current artifacts, current heads
    /// including deletions, or revision history. Permission is resolved in
    /// the query snapshot.
    ///
    /// Scope: any community scope. A query with `h` channels passes
    /// [`Scope::Channels`]; one without passes [`Scope::Community`].
    pub async fn query_artifacts(
        &self,
        scope: Scope,
        reader: &[u8],
        query: &ArtifactQuery,
        count: bool,
    ) -> Result<(Vec<StoredEvent>, i64)> {
        let community = scope.community_key()?;
        let connection = read_connection(self).await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        sqlx::raw_sql(QUERY_SETTINGS_SQL).execute(&mut *tx).await?;
        if count {
            // scope-lint: manual: predicates() -> push_scope() starts WHERE e.community_id = bind
            let mut qb = QueryBuilder::<Postgres>::new("SELECT count(*) AS count FROM events e ");
            predicates(&mut qb, community, reader, query);
            let n: i64 = qb.build_query_scalar().fetch_one(&mut *tx).await?;
            tx.commit().await?;
            return Ok((vec![], n));
        }
        // scope-lint: manual: push_page_query() -> predicates() -> push_scope() starts WHERE e.community_id = bind
        let mut qb = QueryBuilder::<Postgres>::new("");
        push_page_query(&mut qb, community, reader, query);
        let events = rows_to_events(qb.build().fetch_all(&mut *tx).await?)?;
        tx.commit().await?;
        Ok((events, 0))
    }

    /// The current head of one artifact, including a deletion, when the
    /// reader can read the head's channel, with whether it is a deletion.
    /// `named_channels` are the system channels the caller's request names.
    ///
    /// Scope: any community scope (lookup by artifact id). The caller passes
    /// the most specific scope it knows; this is a remaining cross-scope read.
    pub async fn artifact_head(
        &self,
        scope: Scope,
        reader: &[u8],
        artifact: Uuid,
        named_channels: &[Uuid],
    ) -> Result<Option<(StoredEvent, bool)>> {
        let community = scope.community_key()?;
        let mut connection = read_connection(self).await?;
        // scope-lint: manual: push_scope() starts WHERE e.community_id = bind; join on community_id
        let mut qb = QueryBuilder::<Postgres>::new(
            "SELECT e.id,e.pubkey,e.created_at,e.kind,e.tags,e.content,e.sig,e.received_at,e.channel_id,a.deleted FROM events e ",
        );
        qb.push("JOIN artifact_heads a ON a.community_id=e.community_id AND a.event_id=e.id AND a.artifact_id=")
            .push_bind(artifact)
            .push(" ");
        push_scope(&mut qb, community, reader, &[], named_channels.to_vec());
        let Some(row) = qb.build().fetch_optional(&mut *connection).await? else {
            return Ok(None);
        };
        let deleted: bool = sqlx::Row::try_get(&row, "deleted")?;
        Ok(rows_to_events(vec![row])?
            .into_iter()
            .next()
            .map(|head| (head, deleted)))
    }

    /// Open a sync snapshot over `channels`, after confirming in the same
    /// snapshot that the reader can read every one of them.
    /// `statement_timeout` bounds each page read.
    ///
    /// Scope: [`Scope::Channels`] listing the channels to snapshot.
    pub async fn open_artifact_snapshot(
        &self,
        scope: Scope,
        reader: &[u8],
    ) -> Result<std::result::Result<ArtifactSnapshot, SnapshotDenied>> {
        let (community, channels) = scope.channels_key()?;
        let connection = read_connection(self).await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL statement_timeout='2s'")
            .execute(&mut *tx)
            .await?;
        let readable: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM channels c WHERE c.community_id=$1 AND c.id=ANY($2) AND c.deleted_at IS NULL AND (c.visibility='open' OR EXISTS (SELECT 1 FROM channel_members m WHERE m.community_id=c.community_id AND m.channel_id=c.id AND m.pubkey=$3 AND m.removed_at IS NULL AND m.role::text <> 'writer'))",
        )
        .bind(community.as_uuid())
        .bind(channels)
        .bind(reader)
        .fetch_one(&mut *tx)
        .await?;
        if readable != channels.len() as i64 {
            return Ok(Err(SnapshotDenied::Restricted));
        }
        Ok(Ok(ArtifactSnapshot {
            tx,
            community,
            reader: reader.to_vec(),
            channels: channels.to_vec(),
            after: None,
            done: false,
        }))
    }
}
