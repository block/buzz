use super::*;

// scope-lint: fleet: the push sweep lists communities with due wakes; each EXISTS matches its community by o.community_id = c.id
// Use the existing due/recovery indexes. Filtering before LIMIT prevents
// invalid jobs from starving live work.
const DUE_COMMUNITIES_SQL: &str = r#"
    SELECT c.id
    FROM communities c
    WHERE ($1::uuid IS NULL OR c.id > $1)
      AND c.archived_at IS NULL
      AND c.deleted_at IS NULL
      AND c.deletion_state = 'active'
      AND EXISTS (
          SELECT 1
          FROM push_wake_outbox o
          JOIN push_leases l
            ON l.community_id = o.community_id
           AND l.author = o.author
           AND l.installation_id = o.installation_id
           AND l.generation = o.lease_generation
           AND l.endpoint_hash = o.endpoint_hash
          JOIN events e
            ON e.community_id = o.community_id
           AND e.id = o.event_id
           AND e.deleted_at IS NULL
          WHERE o.community_id = c.id
            AND o.expires_at > EXTRACT(EPOCH FROM now())::bigint
            AND o.next_attempt_at <= now()
            AND (o.state = 'pending' OR (o.state = 'sending' AND o.lease_until < now()))
            AND l.active
            AND l.endpoint_enabled
            AND l.expires_at > EXTRACT(EPOCH FROM now())::bigint
      )
    ORDER BY c.id
    LIMIT 64
"#;

/// Read up to 64 communities with eligible due wakes, ordered after `after`.
///
/// This read takes no community admission locks and releases its connection
/// before the caller claims work. A full sweep advances after each page's last
/// ID, so a busy community cannot hide quieter communities beyond the first page.
/// An empty page ends the sweep; newly due work behind the cursor is found on
/// the next sweep. Callers must still claim and revalidate before sending.
pub async fn due_wake_communities(
    pool: &PgPool,
    after: Option<CommunityId>,
) -> Result<Vec<CommunityId>> {
    let mut connection =
        acquire_operation_connection(pool, crate::observability::WriterOperation::Maintenance)
            .await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(DUE_COMMUNITIES_SQL)
        .bind(after.map(|community| *community.as_uuid()))
        .fetch_all(&mut *connection)
        .await?;
    Ok(ids.into_iter().map(CommunityId::from_uuid).collect())
}

/// One message with a live wake for the requesting installation. A listed
/// channel still requires an explicit mention when the reader is not a member.
pub struct PreviewCandidate {
    /// Signed event ID from the requested set.
    pub id: Vec<u8>,
    /// Original event kind for visibility and title checks.
    pub kind: u16,
    /// Exact p tag for visibility of gated event kinds.
    pub reader_tag: bool,
    /// Exact non-attribution tag for listed channel access, or a group
    /// mention ([`Db::push_preview_candidates`]).
    pub mentioned: bool,
    /// Case-insensitive non-attribution tag for agents-only exceptions, or a
    /// group mention ([`Db::push_preview_candidates`]).
    pub tagged: bool,
    /// Whether this message is addressed only to agents.
    pub agents_only: bool,
    /// A top-level kind 9 title claim.
    pub title: bool,
    /// The reader needs the listed-channel mention exception.
    pub needs_mention: bool,
    /// Whether the lease is skip-aware (NIP-PL `skip_aware`). A lease that is
    /// not returns only group mentions, and no wake of it is ever skipped.
    pub skip_aware: bool,
}

impl Db {
    /// Find current delivery candidates in request order for one installation.
    ///
    /// A lease that opted into groups (`groups_generation` equals its
    /// generation) also counts a group mention as a mention and as a tag: the
    /// event is of one of `group_kinds`, sits in a channel, was not written by
    /// the reader, and carries a `g` tag naming a group in canonical lowercase
    /// hyphenated form that the reader was in when the relay received the
    /// event, by the rule delivery reads
    /// ([`Db::member_of_any_at`](crate::Db::member_of_any_at)). The completed
    /// outbox row alone would not show that: a broad filter can match a message
    /// that mentions someone else's group. As the matcher does, it reads the
    /// first `group_limit` distinct groups. Pass no `group_kinds` while the
    /// relay's group mentions are off: no group is then read.
    ///
    /// A skip-aware lease sees every candidate. A lease that opted into groups
    /// without being skip-aware sees only its group mentions.
    ///
    /// Scope: [`Scope::User`]. Cross-scope read of the user's current lease,
    /// outbox, channel membership and message metadata in one writer snapshot.
    #[datastore_span(name = "push_preview_candidates", system = "postgresql")]
    pub async fn push_preview_candidates(
        &self,
        scope: Scope,
        installation: &str,
        ids: &[Vec<u8>],
        group_kinds: &[u32],
        group_limit: usize,
    ) -> Result<Vec<PreviewCandidate>> {
        let (community, actor) = scope.user_key()?;
        if ids.len() > 64 {
            return Err(crate::DbError::InvalidData(
                "too many push candidates".into(),
            ));
        }
        // Aggregate once per candidate, so large tags and message bodies never
        // cross the writer connection. The one-hour lower bound follows the
        // event deadline in match_job and prunes older monthly partitions.
        // A worker claims a batch before sending its first wake. Only a
        // completed outbox entry excludes messages still waiting to send.
        // scope-lint: manual: all joins use the lease's community bound by $1
        let sql = format!(
            r#"
            SELECT e.id, e.kind, facts.reader_tag, facts.agents_only,
                   facts.exact OR (facts.reader_tag AND NOT facts.workflow)
                       OR groups.mentioned AS mentioned,
                   facts.folded OR (facts.any_case AND NOT facts.workflow)
                       OR groups.mentioned AS tagged,
                   (e.kind = 9 AND facts.single_title AND NOT facts.reply) AS title,
                   (cm.pubkey IS NULL AND e.channel_id IS NOT NULL AND e.channel_id <> $5) AS needs_mention,
                   COALESCE(l.skip_aware_generation = l.generation, false) AS skip_aware
              FROM push_leases l
              CROSS JOIN unnest($4::bytea[]) WITH ORDINALITY AS wanted(id, position)
              JOIN push_wake_outbox o ON o.community_id = l.community_id
               AND o.endpoint_hash = l.endpoint_hash AND o.event_id = wanted.id
               AND o.author = l.author AND o.installation_id = l.installation_id
               AND o.lease_generation = l.generation
              JOIN events e ON e.community_id = o.community_id AND e.id = o.event_id
               AND e.deleted_at IS NULL AND octet_length(e.pubkey) = 32
               AND e.created_at >= now() - interval '1 hour'
              CROSS JOIN LATERAL (
                  SELECT count(*) FILTER (WHERE tag->>0='p' AND tag->>1=reader) > 0 AS reader_tag,
                         count(*) FILTER (WHERE tag->>0='p' AND tag->>1=reader
                             AND tag->>3 IS DISTINCT FROM 'owner') > 0 AS exact,
                         count(*) FILTER (WHERE tag->>0='p' AND lower(tag->>1)=reader) > 0 AS any_case,
                         count(*) FILTER (WHERE tag->>0='p' AND lower(tag->>1)=reader
                             AND tag->>3 IS DISTINCT FROM 'owner') > 0 AS folded,
                         count(*) FILTER (WHERE tag='["buzz:workflow","true"]'::jsonb) > 0 AS workflow,
                         count(*) FILTER (WHERE tag->>0='audience' AND tag->>1='agents') > 0 AS agents_only,
                         -- Match buzz_core::nip10::parse_thread_markers on malformed IDs.
                         count(*) FILTER (WHERE tag->>0='e' AND tag->>3='reply'
                             AND (tag->>1) COLLATE "C" ~ '^[0-9A-Fa-f]{{64}}$') > 0 AS reply,
                         (count(*) FILTER (WHERE tag->>0='thread-title') = 1 AND
                          count(*) FILTER (WHERE tag='["thread-title","1"]'::jsonb) = 1) AS single_title
                    FROM jsonb_array_elements(e.tags) AS tags(tag)
                    CROSS JOIN (SELECT encode($2::bytea, 'hex') AS reader) AS actor
              ) facts
              -- CASE keeps the group read off every other lease and message.
              -- The tags read match handlers::groups::mentioned_groups_lenient.
              -- OFFSET 0 keeps it one read: inlined, each use below repeats it.
              CROSS JOIN LATERAL (
                  SELECT CASE WHEN l.groups_generation IS NOT DISTINCT FROM l.generation
                                   AND e.kind = ANY($6::int[])
                                   AND e.channel_id IS NOT NULL AND e.channel_id <> $5
                                   AND e.pubkey <> l.author
                              THEN {in_group} ELSE false END AS mentioned
                  OFFSET 0
              ) groups
              LEFT JOIN channels ch ON ch.community_id = e.community_id
               AND ch.id = e.channel_id AND ch.deleted_at IS NULL
              LEFT JOIN channel_members cm ON cm.community_id = ch.community_id
               AND cm.channel_id = ch.id AND cm.pubkey = o.author
               AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
             WHERE l.community_id = $1 AND l.author = $2 AND l.installation_id = $3
               AND l.active AND l.endpoint_enabled
               AND (l.skip_aware_generation = l.generation OR groups.mentioned)
               AND l.expires_at > EXTRACT(EPOCH FROM now())::bigint
               AND o.expires_at > EXTRACT(EPOCH FROM now())::bigint
               AND o.state = 'delivered'
               AND (cm.pubkey IS NOT NULL OR e.channel_id IS NULL OR e.channel_id = $5
                    OR EXISTS (SELECT 1 FROM channels WHERE community_id = $1
                         AND id = e.channel_id AND {listed}))
             ORDER BY wanted.position LIMIT 64"#,
            listed = crate::store::channel::LISTED_CHANNEL_SQL,
            in_group = member_of_any_at_sql!(
                "$1",
                "ARRAY(SELECT named.id::uuid FROM (\
                     SELECT tag->>1 AS id \
                       FROM jsonb_array_elements(e.tags) WITH ORDINALITY AS tags(tag, place) \
                      WHERE tag->>0 = 'g' AND (tag->>1) COLLATE \"C\" ~ \
                          '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$' \
                      GROUP BY tag->>1 ORDER BY min(place) LIMIT $7) named)",
                "$2",
                "e.received_at"
            )
        );
        let mut connection = crate::runtime::request_deadline::acquire_read(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(actor.to_bytes().as_slice())
            .bind(installation)
            .bind(ids)
            .bind(crate::channel_to_db(None))
            .bind(
                group_kinds
                    .iter()
                    .filter_map(|kind| i32::try_from(*kind).ok())
                    .collect::<Vec<_>>(),
            )
            .bind(i64::try_from(group_limit).unwrap_or(i64::MAX))
            .fetch_all(&mut *connection)
            .await?;
        drop(connection);
        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let needs_mention = row.try_get("needs_mention")?;
            if let Ok(kind) = u16::try_from(row.try_get::<i32, _>("kind")?) {
                candidates.push(PreviewCandidate {
                    id: row.try_get("id")?,
                    kind,
                    reader_tag: row.try_get("reader_tag")?,
                    mentioned: row.try_get("mentioned")?,
                    tagged: row.try_get("tagged")?,
                    agents_only: row.try_get("agents_only")?,
                    title: row.try_get("title")?,
                    needs_mention,
                    skip_aware: row.try_get("skip_aware")?,
                });
            }
        }
        Ok(candidates)
    }
}
