//! Bounded recipient evidence reads. No server read-state or mute authority.
use crate::{
    activity::Cursor, observability, store::personal_read::ELIGIBLE_KINDS, Db, DbError, Result,
};
use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Connection, Row};
use uuid::Uuid;

/// A recipient record, to be joined to a separately verified signed message.
#[derive(Debug, Serialize)]
pub struct Evidence {
    /// Always a mention, preserving conversation grouping in the client.
    pub kind: &'static str,
    /// Signed event id.
    pub id: String,
    /// Authorized destination.
    pub channel_id: Uuid,
    /// Reply's thread root, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_id: Option<String>,
    /// Relay arrival time, for display/order only.
    pub at: i64,
    /// Direct addressing takes precedence over a channel audience.
    pub mention_kind: &'static str,
    /// Channel audience, absent for direct-only rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
}
/// A page may be empty with a continuation when its scan hit revoked records.
pub struct EvidencePage {
    /// Authorized recipient evidence.
    pub rows: Vec<Evidence>,
    /// Last scanned record, never an unread floor.
    pub next: Option<Cursor>,
}

const EVIDENCE: &str = "WITH direct AS MATERIALIZED (
    SELECT event_id,event_created_at,channel_id,root_id,received_at,0 AS rank,NULL::text AS audience
    FROM event_mentions WHERE community_id=$1 AND pubkey_hex=$2
      AND event_kind=ANY($6) AND channel_id IS NOT NULL AND received_at>$3
      AND received_at<=COALESCE($4::timestamptz,'infinity')
      AND ($4::timestamptz IS NULL OR received_at<$4 OR event_id>$5)
    ORDER BY received_at DESC,event_id LIMIT 2000
), channel AS MATERIALIZED (
    SELECT event_id,event_created_at,channel_id,root_id,received_at,1 AS rank,audience
    FROM event_channel_mentions WHERE community_id=$1 AND pubkey_hex=$2 AND received_at>$3
      AND received_at<=COALESCE($4::timestamptz,'infinity')
      AND ($4::timestamptz IS NULL OR received_at<$4 OR event_id>$5)
    ORDER BY received_at DESC,event_id LIMIT 2000
), distinct_recipients AS (
    SELECT DISTINCT ON (event_id) * FROM (SELECT * FROM direct UNION ALL SELECT * FROM channel) both_kinds
    ORDER BY event_id,rank
), scanned AS MATERIALIZED (
    SELECT * FROM distinct_recipients ORDER BY received_at DESC,event_id LIMIT 2000
)
SELECT s.*, (s.rank=0 OR EXISTS (
    SELECT 1 FROM events addressed
    WHERE addressed.community_id=$1 AND addressed.id=s.event_id
      AND addressed.created_at=s.event_created_at
      AND EXISTS (SELECT 1 FROM jsonb_array_elements(addressed.tags) tag
                  WHERE tag->>0='p' AND tag->>1=$2
                    AND NOT (COALESCE(tag->>3,'')='owner' AND EXISTS (
                      SELECT 1 FROM jsonb_array_elements(addressed.tags) marker
                      WHERE marker='[\"buzz:workflow\",\"true\"]'::jsonb)))
)) AS directly_addressed, EXISTS (
    SELECT 1 FROM channel_members cm
    JOIN channels c ON c.community_id=cm.community_id AND c.id=cm.channel_id
    JOIN events e ON e.community_id=cm.community_id AND e.channel_id=cm.channel_id
        AND e.id=s.event_id AND e.created_at=s.event_created_at
    WHERE cm.community_id=$1 AND cm.channel_id=s.channel_id AND cm.pubkey=decode($2,'hex')
      AND cm.removed_at IS NULL AND cm.role<>'writer' AND c.deleted_at IS NULL
      AND c.channel_type IN ('stream', 'forum', 'dm', 'workflow')
      AND (s.rank=0 OR c.channel_type IN ('stream','forum'))
      AND e.deleted_at IS NULL AND e.pubkey<>decode($2,'hex')
) AS visible FROM scanned s ORDER BY received_at DESC,event_id";

impl Db {
    /// List direct and channel recipient evidence with current membership,
    /// independent of personal_read state. Scan at most 2,000 candidates per
    /// index; return a continuation even when authorization removes every row.
    pub async fn mention_evidence(
        &self,
        community: CommunityId,
        actor: &nostr::PublicKey,
        retention_seconds: u32,
        before: Option<&Cursor>,
        limit: usize,
    ) -> Result<EvidencePage> {
        if !(1..=500).contains(&limit) {
            return Err(DbError::InvalidData("invalid evidence page size".into()));
        }
        let before_at = before
            .map(|c| {
                DateTime::from_timestamp_micros(c.micros).ok_or(DbError::InvalidTimestamp(c.micros))
            })
            .transpose()?;
        let before_id = before
            .map(|c| {
                hex::decode(&c.id)
                    .map_err(|_| DbError::InvalidData("invalid evidence cursor".into()))
            })
            .transpose()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::SubscriptionHistory,
        )
        .await?;
        let mut tx = conn.begin().await?;
        sqlx::raw_sql("SET LOCAL statement_timeout='3s'; SET LOCAL jit=off")
            .execute(&mut *tx)
            .await?;
        let found = sqlx::query(EVIDENCE)
            .bind(community.as_uuid())
            .bind(actor.to_hex())
            .bind(Utc::now() - chrono::Duration::seconds(i64::from(retention_seconds)))
            .bind(before_at)
            .bind(before_id)
            // The same message kinds as the direct-mention reader, forum posts
            // and comments included.
            .bind(ELIGIBLE_KINDS.to_vec())
            .fetch_all(&mut *tx)
            .await?;
        let scanned = found.len();
        let mut page = EvidencePage {
            rows: Vec::new(),
            next: None,
        };
        for (index, row) in found.iter().enumerate() {
            let at: DateTime<Utc> = row.try_get("received_at")?;
            let id = hex::encode(row.try_get::<Vec<u8>, _>("event_id")?);
            let cursor = Cursor {
                micros: at.timestamp_micros(),
                rank: 2,
                id: id.clone(),
            };
            if row.try_get::<bool, _>("visible")? {
                page.rows.push(Evidence {
                    kind: "mention",
                    id,
                    channel_id: row.try_get("channel_id")?,
                    root_id: row
                        .try_get::<Option<Vec<u8>>, _>("root_id")?
                        .map(hex::encode),
                    at: at.timestamp(),
                    mention_kind: if row.try_get::<bool, _>("directly_addressed")? {
                        "direct"
                    } else {
                        "channel"
                    },
                    audience: row.try_get("audience")?,
                });
            }
            if page.rows.len() == limit {
                if index + 1 < scanned || scanned == 2000 {
                    page.next = Some(cursor);
                }
                break;
            }
            if index + 1 == scanned && scanned == 2000 {
                page.next = Some(cursor);
            }
        }
        tx.commit().await?;
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    /// Direct rows use the existing mentions reader's channel types.
    #[test]
    fn direct_rows_use_the_legacy_channel_types() {
        let legacy = crate::store::channel::legacy_channel_type_sql("c.channel_type");
        assert!(super::EVIDENCE.contains(&legacy), "{legacy}");
    }
}
