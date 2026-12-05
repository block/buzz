//! Authorize stored NIP-34 metadata against its current repository binding.
//!
//! The shared predicate reads only authoritative database state. It is used
//! before historical/search paging and aggregation, and for live delivery.

use buzz_core::{CommunityId, StoredEvent};
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

use crate::{Db, Result};

/// The persisted NIP-34 kinds that can expose repository metadata.
pub const KINDS: [i32; 10] = {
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

/// Keys needed to determine the visibility of NIP-34 metadata on this relay.
#[derive(Clone, Debug)]
pub struct Reader {
    /// The authenticated reader.
    pub pubkey: [u8; 32],
    /// Private channels permitted by the credential, if it is restricted.
    pub channel_ids: Option<Vec<Uuid>>,
    /// The signer of this relay's derived ref-state events.
    pub relay: [u8; 32],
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

/// Whether a query can return NIP-34 metadata.
pub fn can_match(kinds: Option<&[i32]>) -> bool {
    kinds.is_none_or(|kinds| kinds.is_empty() || kinds.iter().any(|kind| KINDS.contains(kind)))
}

// scope-lint: manual: correlated subqueries on the caller's {event} row, each joined on its community_id
pub(crate) fn push_filter(q: &mut QueryBuilder<Postgres>, event: &str, reader: &Reader) {
    q.push(format!(" AND (CASE WHEN {event}.kind = ANY("));
    q.push_bind(KINDS.to_vec());
    q.push(") THEN ");
    q.push("NOT EXISTS (SELECT 1 FROM (");
    push_required_channels(q, event, &reader.relay);
    q.push(") AS required WHERE ");
    if let Some(channels) = &reader.channel_ids {
        q.push("NOT COALESCE(required.channel_id = ANY(")
            .push_bind(channels.clone())
            .push("), FALSE) OR ");
    }
    push_missing_membership(q, event, Some(&reader.pubkey));
    q.push(")");
    q.push(" ELSE TRUE END)");
}

// Every supported reference must be readable. A missing local coordinate is a
// normal foreign-repo reference. A known binding to a missing or deleted
// channel has no audience. A pinned binding outranks the announcement tag.
// scope-lint: manual: every table joins on {event}.community_id
fn push_required_channels(q: &mut QueryBuilder<Postgres>, event: &str, relay: &[u8; 32]) {
    q.push("WITH source_tags AS (SELECT ");
    q.push(format!(
        "{event}.tags AS tags WHERE {event}.kind NOT IN (30617, 30618)"
    ));
    q.push(format!(
        " UNION ALL SELECT root.tags FROM jsonb_array_elements({event}.tags) AS link(tag) \
          JOIN LATERAL (SELECT parent.tags FROM events parent \
            WHERE parent.community_id = {event}.community_id \
              AND parent.id = CASE WHEN link.tag->>1 ~ '^[0-9a-f]{{64}}$' \
                THEN decode(link.tag->>1, 'hex') END \
              AND parent.kind IN (1617, 1618, 1621) \
            ORDER BY parent.created_at DESC LIMIT 1) root ON TRUE \
          WHERE {event}.kind IN (1617, 1619, 1630, 1631, 1632, 1633) AND ( \
            (link.tag->>0 = 'e' AND COALESCE(link.tag->>3, '') IN ('', 'root', 'reply')) OR \
            (link.tag->>0 = 'E' AND {event}.kind = 1619) OR \
            (link.tag->>0 = 'q' AND {event}.kind = 1631))), \
        coordinates AS (SELECT parts[2] AS name, parts[1] AS owner, FALSE AS relay_state \
          FROM source_tags CROSS JOIN LATERAL jsonb_array_elements(source_tags.tags) AS ref(tag) \
          CROSS JOIN LATERAL regexp_match(ref.tag->>1, '^30617:([0-9a-f]{{64}}):([^:]+)$') part(parts) \
          WHERE ref.tag->>0 = 'a' \
          UNION ALL SELECT {event}.d_tag, encode({event}.pubkey, 'hex'), \
                 {event}.kind = 30618 AND {event}.pubkey = "
    ));
    q.push_bind(relay.to_vec());
    q.push(format!(
        " WHERE {event}.kind IN (30617, 30618)) \
        SELECT ch.id AS channel_id FROM coordinates coord \
        LEFT JOIN git_repo_names repo ON repo.community_id = {event}.community_id \
          AND repo.repo_id = coord.name AND (coord.relay_state OR repo.owner_pubkey = coord.owner) \
        LEFT JOIN LATERAL (SELECT tag->>1 AS channel, TRUE AS has_binding \
          FROM (SELECT announcement.tags FROM events announcement \
            WHERE repo.channel_id IS NULL AND announcement.community_id = {event}.community_id \
              AND announcement.kind = 30617 AND announcement.d_tag = coord.name \
              AND announcement.pubkey = decode(COALESCE(repo.owner_pubkey, coord.owner), 'hex') \
            ORDER BY (announcement.deleted_at IS NULL) DESC, announcement.created_at DESC, announcement.id \
            LIMIT 1) latest \
          CROSS JOIN LATERAL jsonb_array_elements(latest.tags) WITH ORDINALITY AS binding(tag, position) \
          WHERE tag->>0 = 'buzz-channel' ORDER BY position LIMIT 1) legacy ON repo.channel_id IS NULL \
        LEFT JOIN channels ch ON ch.community_id = {event}.community_id AND ch.deleted_at IS NULL \
          AND ch.id = COALESCE(repo.channel_id, CASE WHEN pg_input_is_valid(legacy.channel, 'uuid') \
             THEN legacy.channel::uuid END) \
        WHERE (repo.channel_id IS NOT NULL OR legacy.has_binding) AND (
          ch.id IS NULL OR ch.visibility = 'private')"
    ));
}

// scope-lint: manual: channel_members joined on {event}.community_id
fn push_missing_membership(q: &mut QueryBuilder<Postgres>, event: &str, reader: Option<&[u8; 32]>) {
    q.push(format!(
        "NOT EXISTS (SELECT 1 FROM channel_members member WHERE member.community_id = {event}.community_id
           AND member.channel_id = required.channel_id AND member.removed_at IS NULL AND member.pubkey = "
    ));
    if let Some(reader) = reader {
        q.push_bind(reader.to_vec());
    } else {
        q.push("decode(recipient.pubkey, 'hex')");
    }
    q.push(")");
}

impl Db {
    /// Return the sessions allowed to receive this Git metadata event now.
    pub async fn git_metadata_recipients(
        &self,
        community: CommunityId,
        event: &StoredEvent,
        recipients: &[Recipient],
        relay: &[u8; 32],
    ) -> Result<Vec<Uuid>> {
        if recipients.is_empty() {
            return Ok(Vec::new());
        }
        let tags = serde_json::to_value(&event.event.tags)?;
        let name = crate::event::extract_d_tag(&event.event);
        let recipients: Vec<_> = recipients
            .iter()
            .map(|recipient| {
                serde_json::json!({
                    "id": recipient.id, "pubkey": hex::encode(recipient.pubkey), "channels": recipient.channel_ids,
                })
            })
            .collect();
        // scope-lint: manual: candidate binds community_id; helpers join on it
        let mut q = QueryBuilder::new("WITH candidate AS (SELECT ");
        q.push_bind(*community.as_uuid());
        q.push(" AS community_id, ")
            .push_bind(event.event.kind.as_u16() as i32);
        q.push(" AS kind, ")
            .push_bind(event.event.pubkey.to_bytes().to_vec());
        q.push(" AS pubkey, ").push_bind(name);
        q.push(" AS d_tag, ").push_bind(tags);
        q.push(" AS tags), required AS MATERIALIZED (SELECT channels.channel_id FROM candidate CROSS JOIN LATERAL (");
        push_required_channels(&mut q, "candidate", relay);
        q.push(") AS channels) SELECT recipient.id FROM candidate CROSS JOIN jsonb_to_recordset(");
        q.push_bind(sqlx::types::Json(recipients));
        q.push(concat!(
            ") AS recipient(id uuid, pubkey text, channels uuid[]) ",
            "WHERE NOT EXISTS (SELECT 1 FROM required WHERE ",
            "(recipient.channels IS NOT NULL ",
            "AND NOT COALESCE(required.channel_id = ANY(recipient.channels), FALSE)) OR ",
        ));
        push_missing_membership(&mut q, "candidate", None);
        q.push(")");
        let mut tx = self.pool.begin().await?;
        sqlx::query(crate::event::TIGHTEN_STATEMENT_TIMEOUT_SQL)
            .bind(crate::event::READ_STATEMENT_TIMEOUT)
            .bind(true)
            .execute(&mut *tx)
            .await?;
        let allowed = q.build_query_scalar().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(allowed)
    }
}
