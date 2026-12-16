//! Push wakes as items of the generic outbox (`buzz_db::outbox`, kind
//! [`WAKE_OUTBOX_KIND`]).
//!
//! An item says which lease and event to wake, in a [`WakePayload`]. It holds
//! no endpoint grant: [`revalidate_wake_item`] reads the grant from the
//! current lease row at send time, and only when that lease is still the one
//! the payload names. The lease, its generation, its endpoint, the source
//! event and the item's own claim are all checked in that one read, which is
//! the send-time fence the worker runs before it calls the gateway.
//!
//! An item is queued with [`WAKE_MAX_ATTEMPTS`] attempts and the dedup key
//! [`WakePayload::dedup_key`], so one endpoint is woken once per event.

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row as _};

use super::{acquire_operation_connection, ClaimedWake, RevalidateWakeOutcome};
use crate::outbox::ClaimedItem;
use crate::{DbError, Result};

/// The outbox kind of push wakes.
pub const WAKE_OUTBOX_KIND: &str = "push.wake";

/// Claims allowed for one wake before it fails as exhausted.
pub const WAKE_MAX_ATTEMPTS: i32 = 8;

/// What a `push.wake` item says to deliver. Byte values are lowercase hex.
///
/// Payload-keyed removal (a deleted user or event) reads `author` and
/// `event_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakePayload {
    /// The lease owner's public key.
    pub author: String,
    /// The lease's installation address.
    pub installation_id: String,
    /// The lease generation the matcher saw. A newer lease suppresses the wake.
    pub lease_generation: i64,
    /// The lease's endpoint hash. Part of the dedup key.
    pub endpoint_hash: String,
    /// The accepted event that caused the wake. Part of the dedup key.
    pub event_id: String,
    /// The wake class sent to the gateway.
    pub class: String,
    /// Delivery deadline, in Unix seconds.
    pub expires_at: i64,
}

impl WakePayload {
    /// A payload for the raw byte values the matcher holds.
    pub fn new(
        author: &[u8],
        installation_id: &str,
        lease_generation: i64,
        endpoint_hash: &[u8],
        event_id: &[u8],
        class: &str,
        expires_at: i64,
    ) -> Self {
        Self {
            author: hex::encode(author),
            installation_id: installation_id.to_owned(),
            lease_generation,
            endpoint_hash: hex::encode(endpoint_hash),
            event_id: hex::encode(event_id),
            class: class.to_owned(),
            expires_at,
        }
    }

    /// The payload of a claimed `push.wake` item. Fails with
    /// [`DbError::InvalidData`] for an item of another kind or one whose
    /// payload is not a wake: no retry can fix it.
    pub fn from_item(item: &ClaimedItem) -> Result<Self> {
        if item.kind != WAKE_OUTBOX_KIND {
            return Err(DbError::InvalidData(format!(
                "outbox item kind {:?} is not a push wake",
                item.kind
            )));
        }
        let payload: Self = serde_json::from_value(item.payload.clone())
            .map_err(|e| DbError::InvalidData(format!("push wake payload: {e}")))?;
        // Every value the send-time read binds must decode.
        payload.author_bytes()?;
        payload.endpoint_hash_bytes()?;
        payload.event_id_bytes()?;
        Ok(payload)
    }

    /// The item's payload as stored.
    pub fn to_value(&self) -> Result<serde_json::Value> {
        serde_json::to_value(self).map_err(|e| DbError::InvalidData(format!("push wake: {e}")))
    }

    /// `hex(endpoint_hash):hex(event_id)`, the item's dedup key.
    pub fn dedup_key(&self) -> String {
        format!("{}:{}", self.endpoint_hash, self.event_id)
    }

    /// The lease author's raw public key.
    pub fn author_bytes(&self) -> Result<Vec<u8>> {
        decode("author", &self.author)
    }

    /// The raw endpoint hash.
    pub fn endpoint_hash_bytes(&self) -> Result<Vec<u8>> {
        decode("endpoint_hash", &self.endpoint_hash)
    }

    /// The raw source event id.
    pub fn event_id_bytes(&self) -> Result<Vec<u8>> {
        decode("event_id", &self.event_id)
    }
}

fn decode(name: &str, value: &str) -> Result<Vec<u8>> {
    hex::decode(value).map_err(|e| DbError::InvalidData(format!("push wake {name}: {e}")))
}

/// Revalidate a claimed `push.wake` item immediately before it is sent.
///
/// Returns [`RevalidateWakeOutcome::Deliver`], with the endpoint grant read
/// from the lease row, only while all of these hold: the item still carries
/// `item`'s claim and its lease has not ended; the payload has not expired;
/// the lease is the payload's generation and endpoint, and is active, enabled
/// and unexpired; and the source event exists and is not deleted. The wake's
/// channel is the source event's channel now.
///
/// The returned wake takes `id`, `claim_id`, `attempt` and `queued_at` from
/// the item, so the gateway request id is the item id on every attempt.
pub async fn revalidate_wake_item(
    pool: &PgPool,
    community: CommunityId,
    item: &ClaimedItem,
    payload: &WakePayload,
) -> Result<RevalidateWakeOutcome> {
    let author = payload.author_bytes()?;
    let endpoint_hash = payload.endpoint_hash_bytes()?;
    let event_id = payload.event_id_bytes()?;
    let mut connection =
        acquire_operation_connection(pool, crate::observability::WriterOperation::Maintenance)
            .await?;
    let row = sqlx::query(
        r#"
        SELECT l.endpoint_grant, e.channel_id,
               l.groups_generation IS NOT DISTINCT FROM l.generation AS lease_groups
        FROM outbox o
        JOIN push_leases l
          ON l.community_id = o.community_id
         AND l.author = $5
         AND l.installation_id = $6
         AND l.generation = $7
         AND l.endpoint_hash = $8
        JOIN events e
          ON e.community_id = o.community_id
         AND e.id = $9
         AND e.deleted_at IS NULL
        WHERE o.community_id = $1
          AND o.channel_id = $2
          AND o.id = $3
          AND o.claim_id = $4
          AND o.state = 'pending'
          AND o.next_attempt_at >= now()
          AND $10 > EXTRACT(EPOCH FROM now())::bigint
          AND l.active
          AND l.endpoint_enabled
          AND l.expires_at > EXTRACT(EPOCH FROM now())::bigint
        "#,
    )
    .bind(community.as_uuid())
    .bind(item.channel_id.unwrap_or(crate::HOME_CHANNEL_ID))
    .bind(item.id)
    .bind(item.claim_id)
    .bind(&author)
    .bind(&payload.installation_id)
    .bind(payload.lease_generation)
    .bind(&endpoint_hash)
    .bind(&event_id)
    .bind(payload.expires_at)
    .fetch_optional(&mut *connection)
    .await?;

    let Some(row) = row else {
        return Ok(RevalidateWakeOutcome::Suppressed);
    };
    let queued_at: DateTime<Utc> = item.created_at;
    Ok(RevalidateWakeOutcome::Deliver(Box::new(ClaimedWake {
        community,
        id: item.id,
        claim_id: item.claim_id,
        event_id,
        channel_id: crate::channel_from_db(row.try_get("channel_id")?),
        author,
        installation_id: payload.installation_id.clone(),
        lease_generation: payload.lease_generation,
        endpoint_grant: row.try_get("endpoint_grant")?,
        lease_groups: row.try_get("lease_groups")?,
        class: payload.class.clone(),
        expires_at: payload.expires_at,
        queued_at,
        attempt: item.attempt,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn payload() -> WakePayload {
        WakePayload::new(
            &[0xa1; 32],
            "install",
            3,
            &[0xb2; 32],
            &[0xc3; 32],
            "default",
            99,
        )
    }

    fn item(kind: &str, payload: serde_json::Value) -> ClaimedItem {
        ClaimedItem {
            community: CommunityId::from_uuid(Uuid::new_v4()),
            channel_id: None,
            id: Uuid::new_v4(),
            kind: kind.to_owned(),
            payload,
            attempt: 1,
            max_attempts: WAKE_MAX_ATTEMPTS,
            created_at: Utc::now(),
            claim_id: Uuid::new_v4(),
        }
    }

    #[test]
    fn dedup_key_is_endpoint_then_event_in_hex() {
        let key = payload().dedup_key();
        assert_eq!(key, format!("{}:{}", "b2".repeat(32), "c3".repeat(32)));
        assert_eq!(key.len(), 129);
        assert!(key.len() <= crate::outbox::MAX_DEDUP_KEY_LEN);
    }

    #[test]
    fn payload_round_trips_through_a_claimed_item() {
        let want = payload();
        let got = WakePayload::from_item(&item(WAKE_OUTBOX_KIND, want.to_value().expect("encode")))
            .expect("decode");
        assert_eq!(got, want);
        assert_eq!(got.author_bytes().expect("author"), vec![0xa1; 32]);
        assert_eq!(got.endpoint_hash_bytes().expect("endpoint"), vec![0xb2; 32]);
        assert_eq!(got.event_id_bytes().expect("event"), vec![0xc3; 32]);
    }

    #[test]
    fn payload_keys_are_the_documented_names() {
        let value = payload().to_value().expect("encode");
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "author",
                "class",
                "endpoint_hash",
                "event_id",
                "expires_at",
                "installation_id",
                "lease_generation"
            ]
        );
        assert_eq!(value["author"], "a1".repeat(32));
        assert_eq!(value["event_id"], "c3".repeat(32));
    }

    #[test]
    fn items_that_are_not_wakes_are_invalid_data() {
        let good = payload().to_value().expect("encode");
        let mut bad_hex = good.clone();
        bad_hex["author"] = "not hex".into();
        let mut missing = good.clone();
        missing.as_object_mut().expect("object").remove("class");
        for bad in [
            item("other.kind", good),
            item(WAKE_OUTBOX_KIND, bad_hex),
            item(WAKE_OUTBOX_KIND, missing),
            item(WAKE_OUTBOX_KIND, serde_json::json!([])),
        ] {
            assert!(
                matches!(WakePayload::from_item(&bad), Err(DbError::InvalidData(_))),
                "{bad:?}"
            );
        }
    }
}
