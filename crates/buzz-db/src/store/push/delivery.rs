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
    /// Non-deleted message, for the relay's tag checks only.
    pub event: buzz_core::StoredEvent,
    /// The reader needs the listed-channel mention exception.
    pub needs_mention: bool,
    /// Quiet by the same frontier rules as final delivery, before tag overrides.
    pub quiet: bool,
}

impl Db {
    /// Find current delivery candidates in request order for one installation.
    ///
    /// Scope: [`Scope::User`]. Cross-scope read of the user's current lease,
    /// outbox, channel membership and message metadata in one writer snapshot.
    #[datastore_span(name = "push_preview_candidates", system = "postgresql")]
    pub async fn push_preview_candidates(
        &self,
        scope: Scope,
        installation: &str,
        ids: &[Vec<u8>],
        mutes: bool,
    ) -> Result<Vec<PreviewCandidate>> {
        let (community, actor) = scope.user_key()?;
        if ids.len() > 64 {
            return Err(crate::DbError::InvalidData(
                "too many push candidates".into(),
            ));
        }
        let (columns, joins) = if mutes {
            (read_state::MUTE_COLUMNS, read_state::MUTE_JOINS)
        } else {
            ("", "")
        };
        // The endpoint/event unique index bounds each candidate. A wake can
        // reach the device before the gateway acknowledges it to the worker.
        // scope-lint: manual: all joins use the lease's community bound by $1
        let sql = format!(
            r#"
            SELECT e.id, e.pubkey, e.created_at, e.kind, e.tags, e.content, e.sig,
                   e.received_at, e.channel_id, cm.pubkey IS NULL AS needs_mention
                   {columns}
              FROM push_leases l
              CROSS JOIN unnest($5::bytea[]) WITH ORDINALITY AS wanted(id, position)
              JOIN push_wake_outbox o ON o.community_id = l.community_id
               AND o.endpoint_hash = l.endpoint_hash AND o.event_id = wanted.id
               AND o.author = l.author AND o.installation_id = l.installation_id
               AND o.lease_generation = l.generation
              JOIN events e ON e.community_id = o.community_id AND e.id = o.event_id
               AND e.deleted_at IS NULL
              LEFT JOIN channels ch ON ch.community_id = e.community_id
               AND ch.id = e.channel_id AND ch.deleted_at IS NULL
              LEFT JOIN channel_members cm ON cm.community_id = ch.community_id
               AND cm.channel_id = ch.id AND cm.pubkey = o.author
               AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
              {joins}
             WHERE l.community_id = $1 AND l.author = $2 AND l.installation_id = $3
               AND l.active AND l.endpoint_enabled AND l.skip_aware_generation = l.generation
               AND l.expires_at > EXTRACT(EPOCH FROM now())::bigint
               AND o.expires_at > EXTRACT(EPOCH FROM now())::bigint
               AND (o.state = 'delivered' OR (o.state = 'sending' AND o.lease_until >= now()))
               AND (cm.pubkey IS NOT NULL OR e.channel_id IS NULL OR e.channel_id = $6
                    OR EXISTS (SELECT 1 FROM channels WHERE community_id = $1
                         AND id = e.channel_id AND {listed}))
             ORDER BY wanted.position LIMIT 64"#,
            listed = crate::store::channel::LISTED_CHANNEL_SQL
        );
        let mut connection = acquire_operation_connection(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(actor.to_bytes().as_slice())
            .bind(installation)
            .bind(crate::store::activity::HORIZON_SECONDS as f64)
            .bind(ids)
            .bind(crate::channel_to_db(None))
            .fetch_all(&mut *connection)
            .await?;
        drop(connection);
        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let needs_mention = row.try_get("needs_mention")?;
            let quiet = mutes && read_state::quiet_at_send(&row)?;
            if let Some(event) = crate::event::row_to_stored_event(row)? {
                candidates.push(PreviewCandidate {
                    event,
                    needs_mention,
                    quiet,
                });
            }
        }
        Ok(candidates)
    }
}
