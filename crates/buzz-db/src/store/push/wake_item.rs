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
//! An item is queued with [`WAKE_MAX_ATTEMPTS`] (no claim limit) and the dedup
//! key [`WakePayload::dedup_key`], so one endpoint is woken once per event.

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row as _};

use super::{acquire_operation_connection, ClaimedWake, RevalidateWakeOutcome};
use crate::outbox::ClaimedItem;
use crate::{DbError, Result};

/// The outbox kind of push wakes.
pub const WAKE_OUTBOX_KIND: &str = "push.wake";

/// The `max_attempts` of a wake item: no claim limit. The worker fails a wake
/// on its 8th attempt only when the gateway answers it with an error, as the
/// legacy queue does; an attempt that sent nothing spends none, and a claim
/// whose lease ended without a finish never fails a wake by itself. The
/// payload's `expires_at` ends every wake within the hour.
pub const WAKE_MAX_ATTEMPTS: i32 = i32::MAX;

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
    /// A payload for the raw byte values the matcher holds. `author`,
    /// `endpoint_hash` and `event_id` must each be 32 bytes; they are stored
    /// as canonical lowercase hex, the form payload-keyed removal selects by.
    pub fn new(
        author: &[u8],
        installation_id: &str,
        lease_generation: i64,
        endpoint_hash: &[u8],
        event_id: &[u8],
        class: &str,
        expires_at: i64,
    ) -> Result<Self> {
        Ok(Self {
            author: encode("author", author)?,
            installation_id: installation_id.to_owned(),
            lease_generation,
            endpoint_hash: encode("endpoint_hash", endpoint_hash)?,
            event_id: encode("event_id", event_id)?,
            class: class.to_owned(),
            expires_at,
        })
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
        // Every value must be canonical hex: a differently cased id would
        // still match the lease and event bytes, but escape payload-keyed
        // removal.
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

/// Bytes of a 32-byte value as canonical lowercase hex.
fn encode(name: &str, bytes: &[u8]) -> Result<String> {
    if bytes.len() != 32 {
        return Err(DbError::InvalidData(format!(
            "push wake {name} must be 32 bytes, not {}",
            bytes.len()
        )));
    }
    Ok(hex::encode(bytes))
}

/// The 32 bytes of canonical hex: exactly 64 lowercase hex digits.
fn decode(name: &str, value: &str) -> Result<Vec<u8>> {
    let canonical = value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !canonical {
        return Err(DbError::InvalidData(format!(
            "push wake {name} must be 64 lowercase hex digits"
        )));
    }
    hex::decode(value).map_err(|e| DbError::InvalidData(format!("push wake {name}: {e}")))
}

/// Revalidate a claimed `push.wake` item immediately before it is sent.
///
/// Returns [`RevalidateWakeOutcome::Deliver`], with the endpoint grant read
/// from the lease row, only while all of these hold: the item still carries
/// `item`'s claim and its lease has not ended; the payload has not expired;
/// the lease is the payload's generation and endpoint, and is active, enabled
/// and unexpired; the source event exists and is not deleted; and the
/// community is not archived. The wake's channel is the source event's
/// channel now.
///
/// An archived community gives [`RevalidateWakeOutcome::Archived`] when
/// everything else holds. The legacy queue never claims its wakes, and
/// archiving leaves the community active for writes, so this read is the
/// only check that keeps its wakes from the gateway.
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
               l.groups_generation IS NOT DISTINCT FROM l.generation AS lease_groups,
               c.archived_at IS NOT NULL AS archived
        FROM outbox o
        JOIN communities c ON c.id = o.community_id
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
    if row.try_get::<bool, _>("archived")? {
        return Ok(RevalidateWakeOutcome::Archived);
    }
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
        .expect("payload")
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

    #[test]
    fn only_canonical_lowercase_32_byte_hex_is_accepted() {
        let good = payload().to_value().expect("encode");
        for (field, bad) in [
            ("author", "A1".repeat(32)),
            ("event_id", "C3".repeat(32)),
            ("endpoint_hash", "B2".repeat(32)),
            ("event_id", "c3".repeat(31)),
            ("author", "a1".repeat(33)),
            ("event_id", format!("0x{}", "c3".repeat(31))),
        ] {
            let mut value = good.clone();
            value[field] = bad.clone().into();
            assert!(
                matches!(
                    WakePayload::from_item(&item(WAKE_OUTBOX_KIND, value)),
                    Err(DbError::InvalidData(_))
                ),
                "{field}: {bad}"
            );
        }
    }

    #[test]
    fn a_payload_is_built_only_from_32_byte_values() {
        let build = |author: &[u8], endpoint: &[u8], event: &[u8]| {
            WakePayload::new(author, "install", 1, endpoint, event, "default", 1)
        };
        assert!(build(&[1; 32], &[2; 32], &[3; 32]).is_ok());
        for (a, e, v) in [(31, 32, 32), (32, 33, 32), (32, 32, 0)] {
            assert!(
                matches!(
                    build(&vec![1; a], &vec![2; e], &vec![3; v]),
                    Err(DbError::InvalidData(_))
                ),
                "{a} {e} {v}"
            );
        }
    }
}
