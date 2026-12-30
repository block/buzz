//! Shared read-only discovery of current community memberships.

use super::{UserDeletionStore, MAX_COMMUNITIES};
use crate::{DbError, Result};
use serde_json::{json, Value};
use uuid::Uuid;

/// Normalize a hex public key or NIP-19 npub to Buzz's lowercase hex form.
/// This does not resolve an email, account, or other keys owned by the person.
pub fn normalize_user_deletion_pubkey(input: &str) -> Result<String> {
    let is_hex = input.len() == 64 && input.bytes().all(|b| b.is_ascii_hexdigit());
    if !is_hex && !input.starts_with("npub1") {
        return Err(invalid_pubkey());
    }
    nostr::PublicKey::parse(input)
        .map(|key| key.to_hex())
        .map_err(|_| invalid_pubkey())
}

fn invalid_pubkey() -> DbError {
    DbError::DeletionSafety("expected a 64-character hex public key or an npub".into())
}

#[derive(sqlx::FromRow)]
struct Membership {
    community_id: Uuid,
    host: String,
    owned: bool,
    via_agent: bool,
    via_human: bool,
    other_owners: i64,
    other_members: i64,
}

impl UserDeletionStore {
    /// List current memberships and communities owned by the subject or a direct agent.
    pub async fn generate_inventory(&self, pubkey: &str) -> Result<Value> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        let inventory = generate_inventory_on(&mut tx, pubkey).await?;
        tx.commit().await?;
        Ok(inventory)
    }
}

// Submission uses its existing transaction, including when the pool has one connection.
pub(super) async fn generate_inventory_on(
    conn: &mut sqlx::PgConnection,
    pubkey: &str,
) -> Result<Value> {
    // scope-lint: fleet: operator inventory of one pubkey's memberships in every community
    let pubkey = normalize_user_deletion_pubkey(pubkey)?;
    sqlx::query("SET LOCAL statement_timeout = '30s'")
        .execute(&mut *conn)
        .await?;
    // Operator-global discovery: deliberately do not apply the product's
    // active-community filters. One statement gives one membership snapshot.
    // scope-lint: roster: the inventory counts every active member, writers included
    let rows = sqlx::query_as::<_, Membership>(concat!(
        "WITH owners AS (",
        include_str!("community_owners.sql"),
        "),
             matches AS (
                 SELECT community_id FROM owners
                 UNION SELECT community_id FROM relay_members WHERE pubkey = $1
                 UNION SELECT community_id FROM channel_members WHERE pubkey = decode($1, 'hex') AND removed_at IS NULL
             )
             SELECT c.id AS community_id, c.host,
                    COALESCE(o.other_owners = 0, false) AS owned,
                    COALESCE(o.via_agent, false) AS via_agent,
                    COALESCE(o.via_human, false) AS via_human,
                    COALESCE(o.other_owners, 0) AS other_owners,
                    CASE WHEN o.community_id IS NULL THEN 0 ELSE (
                        SELECT count(*) FROM (
                            SELECT pubkey FROM relay_members WHERE community_id=c.id
                            UNION SELECT encode(pubkey,'hex') FROM channel_members
                                  WHERE community_id=c.id AND removed_at IS NULL
                        ) AS members WHERE members.pubkey <> $1 AND NOT EXISTS (
                            SELECT 1 FROM users a WHERE a.community_id=c.id
                            AND a.agent_owner_pubkey=decode($1,'hex') AND encode(a.pubkey,'hex')=members.pubkey)
                    ) END AS other_members
             FROM matches m JOIN communities c ON c.id = m.community_id
             LEFT JOIN owners o ON o.community_id = c.id ORDER BY c.id LIMIT $2"
    ))
    .bind(&pubkey)
    .bind((MAX_COMMUNITIES + 1) as i64)
    .fetch_all(&mut *conn)
    .await?;
    if rows.len() > MAX_COMMUNITIES {
        return Err(DbError::DeletionSafety(format!(
            "inventory exceeds {MAX_COMMUNITIES} communities; no partial inventory returned"
        )));
    }
    let communities = rows
        .into_iter()
        .map(|row| {
            let mut entry = json!({
                "community_id": row.community_id,
                "label": row.host,
                "relationship": if row.owned { "owner" } else { "participant" },
            });
            if row.via_agent || row.via_human {
                entry["owned_by_human"] = row.via_human.into();
                entry["other_owner_count"] = row.other_owners.into();
                entry["other_member_count"] = row.other_members.into();
            }
            if row.via_agent {
                entry["owned_by_agent"] = true.into();
            }
            entry
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "communities": communities,
        // Version 4 adds the request-wide purge_global stage.
        "workflow_version": 4,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::ToBech32;

    #[test]
    fn public_key_formats_identify_the_same_subject() {
        let hex = "5e4083a7a793d02575876eaf47932b4835999f5af2653d26250a909b450da7c9";
        let npub = nostr::PublicKey::parse(hex).unwrap().to_bech32().unwrap();
        for input in [hex.to_owned(), hex.to_uppercase(), npub] {
            assert_eq!(normalize_user_deletion_pubkey(&input).unwrap(), hex);
        }
        for input in [
            "",
            "alice@example.com",
            "demo:alice",
            "npub1invalid",
            "abcdef",
        ] {
            assert!(normalize_user_deletion_pubkey(input).is_err());
        }
    }
}
