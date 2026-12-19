//! Bounded upload evidence queries for user media cleanup.
use crate::Scope;
use crate::{Db, DbError, Result};
use uuid::Uuid;

use super::agent_ownership::{self, UserDeletionTargets, MAX_TARGETS};

impl UserDeletionTargets {
    fn communities(&self) -> Vec<Uuid> {
        self.agents
            .iter()
            .map(|(community, _)| *community)
            .collect()
    }

    fn agent_keys(&self) -> Result<Vec<Vec<u8>>> {
        self.agents.iter().map(|(_, key)| decode_key(key)).collect()
    }
}

fn decode_key(key: &str) -> Result<Vec<u8>> {
    hex::decode(super::normalize_user_deletion_pubkey(key)?)
        .map_err(|error| DbError::InvalidData(error.to_string()))
}

// scope-lint: fleet: recorded communities for deletion candidates across all uploads
const COMMUNITIES_SQL: &str = r#"SELECT sha256 COLLATE "C" AS hash, community_id FROM media_uploaders
               WHERE sha256 = ANY($1) AND (sha256 COLLATE "C", community_id) > ($2, $3)
               UNION
               SELECT object_id COLLATE "C", community_id FROM audit_log
               WHERE action = 'media_uploaded' AND object_id = ANY($1)
                 AND (object_id COLLATE "C", community_id) > ($2, $3)
               ORDER BY 1, 2 LIMIT 500"#;

// scope-lint: fleet: user media cleanup reads the user's uploads in every community
const CANDIDATES_SQL: &str = r#"WITH candidates AS MATERIALIZED (SELECT sha256 FROM (
                SELECT sha256 COLLATE "C" AS sha256 FROM media_uploaders
                WHERE pubkey = ANY($1::bytea[])
                  AND (pubkey = $4 OR (community_id, pubkey) IN (SELECT * FROM unnest($5::uuid[], $6::bytea[])))
                  AND sha256 COLLATE "C" > $2
                UNION
                SELECT object_id COLLATE "C" AS sha256 FROM audit_log
                WHERE action = 'media_uploaded' AND actor_pubkey = ANY($1::bytea[])
                  AND (actor_pubkey = $4 OR (community_id, actor_pubkey) IN (SELECT * FROM unnest($5::uuid[], $6::bytea[])))
                  AND object_id COLLATE "C" > $2
             ) uploads ORDER BY sha256 COLLATE "C" LIMIT $3)
             SELECT sha256, EXISTS (
                 SELECT 1 FROM media_uploaders m
                 WHERE m.sha256 = candidates.sha256 COLLATE "default" AND NOT (m.pubkey = $4 OR (m.community_id, m.pubkey) IN (SELECT * FROM unnest($5::uuid[], $6::bytea[])))
             ) OR EXISTS (
                 SELECT 1 FROM audit_log a
                 WHERE a.action = 'media_uploaded' AND a.object_id = candidates.sha256 COLLATE "default"
                   AND NOT (a.actor_pubkey = $4 OR (a.community_id, a.actor_pubkey) IN (SELECT * FROM unnest($5::uuid[], $6::bytea[])))
             ) AS shared FROM candidates ORDER BY sha256 COLLATE "C""#;

impl Db {
    /// Fetch direct agent ownership per community on every invocation and retry.
    ///
    /// Scope: [`Scope::Fleet`].
    pub async fn user_media_targets(
        &self,
        scope: Scope,
        pubkey: &str,
    ) -> Result<UserDeletionTargets> {
        scope.fleet_key()?;
        let human = super::normalize_user_deletion_pubkey(pubkey)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout = '120s'")
            .execute(&mut *tx)
            .await?;
        let targets = agent_ownership::discover(
            &mut tx,
            &human,
            None,
            false,
            agent_ownership::DiscoveryLimit::TargetKeys,
        )
        .await?;
        tx.commit().await?;
        Ok(targets)
    }

    /// Page through target upload hashes and classify sharing across all communities.
    /// An empty cursor starts the scan. Storage-only claims are discovered separately.
    ///
    /// Scope: [`Scope::Fleet`].
    pub async fn user_media_candidates(
        &self,
        scope: Scope,
        targets: &UserDeletionTargets,
        after: &str,
        limit: u16,
    ) -> Result<Vec<(String, bool)>> {
        scope.fleet_key()?;
        let keys = validate_keys(&targets.pubkeys())?;
        if !(1..=500).contains(&limit) {
            return Err(DbError::InvalidData(
                "media page size must be 1..=500".into(),
            ));
        }
        if !after.is_empty() {
            validate_hash(after)?;
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout = '120s'")
            .execute(&mut *tx)
            .await?;
        let hashes: Vec<(String, bool)> = sqlx::query_as(CANDIDATES_SQL)
            .bind(keys)
            .bind(after)
            .bind(i64::from(limit))
            .bind(decode_key(&targets.human)?)
            .bind(targets.communities())
            .bind(targets.agent_keys()?)
            .fetch_all(&mut *tx)
            .await?;
        for (hash, _) in &hashes {
            validate_hash(hash)?;
        }
        tx.commit().await?;
        Ok(hashes)
    }

    /// Return only candidate hashes with an uploader outside the target set in either DB source.
    /// Call this for storage-discovered candidates too, before deleting anything.
    ///
    /// Scope: [`Scope::Fleet`].
    pub async fn user_media_shared_hashes(
        &self,
        scope: Scope,
        targets: &UserDeletionTargets,
        hashes: &[String],
    ) -> Result<Vec<String>> {
        scope.fleet_key()?;
        validate_keys(&targets.pubkeys())?;
        if hashes.len() > 500 {
            return Err(DbError::InvalidData(
                "media evidence batch exceeds 500 hashes".into(),
            ));
        }
        for hash in hashes {
            validate_hash(hash)?;
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout = '120s'")
            .execute(&mut *tx)
            .await?;
        let shared = sqlx::query_scalar(
            r#"SELECT candidate FROM unnest($2::text[]) AS candidates(candidate)
             WHERE EXISTS (
                 SELECT 1 FROM media_uploaders
                 WHERE sha256 = candidate AND NOT (pubkey = $1 OR (community_id, pubkey) IN (SELECT * FROM unnest($3::uuid[], $4::bytea[])))
             ) OR EXISTS (
                 SELECT 1 FROM audit_log
                 WHERE action = 'media_uploaded' AND object_id = candidate
                   AND NOT (actor_pubkey = $1 OR (community_id, actor_pubkey) IN (SELECT * FROM unnest($3::uuid[], $4::bytea[])))
             ) ORDER BY candidate COLLATE "C""#,
        )
        .bind(decode_key(&targets.human)?)
        .bind(hashes)
        .bind(targets.communities())
        .bind(targets.agent_keys()?)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(shared)
    }

    /// Page through communities with recorded uploads for a batch of exclusive candidates.
    /// Both sources preserve historical community IDs after a user leaves.
    ///
    /// Scope: [`Scope::Fleet`].
    pub async fn user_media_communities(
        &self,
        scope: Scope,
        hashes: &[String],
        after: (&str, Uuid),
    ) -> Result<Vec<(String, Uuid)>> {
        scope.fleet_key()?;
        if hashes.len() > 500 {
            return Err(DbError::InvalidData(
                "media evidence batch exceeds 500 hashes".into(),
            ));
        }
        for hash in hashes {
            validate_hash(hash)?;
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout = '120s'")
            .execute(&mut *tx)
            .await?;
        let pairs = sqlx::query_as(COMMUNITIES_SQL)
            .bind(hashes)
            .bind(after.0)
            .bind(after.1)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(pairs)
    }

    /// Remove the target set's ownership rows only after storage cleanup succeeds.
    /// Audit history and publication moderation records are retained.
    ///
    /// Scope: [`Scope::Fleet`].
    pub async fn remove_user_media_uploader(
        &self,
        scope: Scope,
        targets: &UserDeletionTargets,
        hash: &str,
    ) -> Result<u64> {
        scope.fleet_key()?;
        validate_keys(&targets.pubkeys())?;
        validate_hash(hash)?;
        Ok(sqlx::query(
            "DELETE FROM media_uploaders WHERE sha256 = $2
             AND (pubkey = $1 OR (community_id, pubkey) IN (SELECT * FROM unnest($3::uuid[], $4::bytea[])))",
        )
        .bind(decode_key(&targets.human)?)
        .bind(hash)
        .bind(targets.communities())
        .bind(targets.agent_keys()?)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }
}

/// Tables media cleanup changes, for the table registry's check. Stored files
/// are outside the database. Written by hand: keep it in sync with the media
/// cleanup SQL.
#[cfg(test)]
pub(super) const CLEANED_TABLES: &[&str] = &["media_uploaders"];

fn validate_keys(pubkeys: &[String]) -> Result<Vec<Vec<u8>>> {
    if pubkeys.is_empty() || pubkeys.len() > MAX_TARGETS {
        return Err(DbError::InvalidData(
            "media target set must contain 1..=10000 keys".into(),
        ));
    }
    pubkeys
        .iter()
        .map(|key| {
            let key = super::normalize_user_deletion_pubkey(key)?;
            hex::decode(key).map_err(|error| DbError::InvalidData(error.to_string()))
        })
        .collect()
}

fn validate_hash(hash: &str) -> Result<()> {
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(DbError::InvalidData("invalid upload hash".into()));
    }
    Ok(())
}

#[cfg(test)]
mod postgres_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn candidates_page_by_user_and_sharing_joins_both_sources() {
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let db = Db::from_pool(pool.clone());
        let alice = nostr::Keys::generate().public_key().to_hex();
        let bob = nostr::Keys::generate().public_key().to_hex();
        let community = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO communities(id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("{community}.media.example"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO media_uploaders(community_id, sha256, pubkey)
            SELECT $1, lpad(to_hex(n), 64, '0'), decode($2, 'hex') FROM generate_series(1, 501) n",
        )
        .bind(community)
        .bind(&alice)
        .execute(&pool)
        .await
        .unwrap();
        // Alice's duplicate audit evidence must not duplicate candidate 1.
        // Audit-only candidate 502 is also returned. Bob's unrelated 503 is not.
        for (seq, hash, actor) in [
            (1, 1, &alice),
            (2, 502, &alice),
            (3, 2, &bob),
            (4, 503, &bob),
            (5, 504, &bob),
        ] {
            sqlx::query(
                "INSERT INTO audit_log(community_id, seq, hash, action, actor_pubkey, object_id)
                VALUES ($1, $2, decode($3, 'hex'), 'media_uploaded', decode($4, 'hex'), $5)",
            )
            .bind(community)
            .bind(i64::from(seq))
            .bind(format!("{seq:064x}"))
            .bind(actor)
            .bind(format!("{hash:064x}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO media_uploaders(community_id, sha256, pubkey) VALUES ($1, $2, decode($3, 'hex'))")
            .bind(community).bind(format!("{:064x}", 502)).bind(&bob)
            .execute(&pool).await.unwrap();
        let keys = db.user_media_targets(Scope::Fleet, &alice).await.unwrap();
        let first = db
            .user_media_candidates(Scope::Fleet, &keys, "", 500)
            .await
            .unwrap();
        assert_eq!(first.len(), 500);
        assert_eq!(first[0], (format!("{:064x}", 1), false));
        assert!(first[1].1);
        let second = db
            .user_media_candidates(Scope::Fleet, &keys, &first[499].0, 500)
            .await
            .unwrap();
        assert_eq!(
            second,
            vec![
                (format!("{:064x}", 501), false),
                (format!("{:064x}", 502), true)
            ]
        );
        assert!(db
            .user_media_candidates(Scope::Fleet, &keys, &second[1].0, 500)
            .await
            .unwrap()
            .is_empty());
        // 504 models a candidate found only in storage for Alice: Bob's DB
        // evidence still protects it although Alice has no DB claim for it.
        let candidates: Vec<_> = [1, 2, 502, 504]
            .into_iter()
            .map(|i| format!("{i:064x}"))
            .collect();
        assert_eq!(
            db.user_media_shared_hashes(Scope::Fleet, &keys, &candidates)
                .await
                .unwrap(),
            candidates[1..]
        );
        assert!(db
            .user_media_candidates(Scope::Fleet, &keys, "", 501)
            .await
            .is_err());
        assert!(db
            .user_media_shared_hashes(Scope::Fleet, &keys, &vec!["a".repeat(64); 501])
            .await
            .is_err());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_agents_retain_community_scope_and_upload_history() {
        use nostr::nips::nip19::ToBech32;
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let db = Db::from_pool(pool.clone());
        let alice_key = nostr::Keys::generate().public_key();
        let alice = alice_key.to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let bob = nostr::Keys::generate().public_key().to_hex();
        let bobs_agent = nostr::Keys::generate().public_key().to_hex();
        let communities = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()];
        for community in communities {
            sqlx::query("INSERT INTO communities(id, host) VALUES ($1, $2)")
                .bind(community)
                .bind(format!("{community}.media.example"))
                .execute(&pool)
                .await
                .unwrap();
            for person in [&alice, &bob] {
                sqlx::query(
                    "INSERT INTO users(community_id, pubkey) VALUES ($1, decode($2, 'hex'))",
                )
                .bind(community)
                .bind(person)
                .execute(&pool)
                .await
                .unwrap();
            }
            for (key, owner) in [(&agent, &alice), (&bobs_agent, &bob)] {
                sqlx::query(
                    "INSERT INTO users(community_id, pubkey, agent_owner_pubkey, deactivated_at)
                    VALUES ($1, decode($2, 'hex'), decode($3, 'hex'), NOW())",
                )
                .bind(community)
                .bind(key)
                .bind(owner)
                .execute(&pool)
                .await
                .unwrap();
            }
        }
        let keys = db
            .user_media_targets(Scope::Fleet, &alice_key.to_bech32().unwrap())
            .await
            .unwrap();
        let mut expected = vec![alice.clone(), agent.clone()];
        expected.sort();
        assert_eq!(keys.pubkeys(), expected);
        assert_eq!(keys.agents.len(), 2); // Deactivated profiles retain ownership for retries.
        assert_eq!(
            db.user_media_targets(Scope::Fleet, &agent)
                .await
                .unwrap()
                .pubkeys(),
            vec![agent.clone()]
        );
        let hashes: Vec<_> = (1..=5).map(|n| format!("{n:064x}")).collect();
        for (index, owner, community) in [
            (0, &alice, communities[0]),
            (0, &agent, communities[1]),
            (1, &agent, communities[1]),
            (2, &alice, communities[0]),
            (2, &bob, communities[1]),
            (3, &bobs_agent, communities[0]),
        ] {
            sqlx::query(
                "INSERT INTO media_uploaders(community_id, sha256, pubkey)
                VALUES ($1, $2, decode($3, 'hex'))",
            )
            .bind(community)
            .bind(&hashes[index])
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        }
        // Internal sharing in audit must not protect 1; outside audit protects 2.
        // Agent's audit-only 5 must be discovered.
        for (seq, index, actor) in [(1, 0, &agent), (2, 1, &bob), (3, 4, &agent)] {
            sqlx::query(
                "INSERT INTO audit_log(community_id, seq, hash, action, actor_pubkey, object_id)
                VALUES ($1, $2, decode($3, 'hex'), 'media_uploaded', decode($4, 'hex'), $5)",
            )
            .bind(communities[0])
            .bind(i64::from(seq))
            .bind(format!("{seq:064x}"))
            .bind(actor)
            .bind(&hashes[index])
            .execute(&pool)
            .await
            .unwrap();
        }
        let candidates = vec![
            hashes[0].clone(),
            hashes[1].clone(),
            hashes[2].clone(),
            hashes[4].clone(),
        ];
        assert_eq!(
            db.user_media_candidates(Scope::Fleet, &keys, "", 500)
                .await
                .unwrap(),
            candidates
                .iter()
                .map(|h| (h.clone(), hashes[1..3].contains(h)))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            db.user_media_shared_hashes(Scope::Fleet, &keys, &candidates)
                .await
                .unwrap(),
            hashes[1..3]
        );
        assert_eq!(
            db.remove_user_media_uploader(Scope::Fleet, &keys, &hashes[0])
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            db.remove_user_media_uploader(Scope::Fleet, &keys, &hashes[2])
                .await
                .unwrap(),
            1
        );
        let remaining: Vec<String> = sqlx::query_scalar(
            "SELECT encode(pubkey, 'hex') FROM media_uploaders WHERE sha256 = $1",
        )
        .bind(&hashes[2])
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, vec![bob]);
        assert_eq!(
            db.remove_user_media_uploader(Scope::Fleet, &keys, &hashes[0])
                .await
                .unwrap(),
            0
        );
        let pairs = db
            .user_media_communities(Scope::Fleet, &candidates, ("", Uuid::nil()))
            .await
            .unwrap();
        // Hash 1 now has audit evidence only; hash 3 is shared across both communities.
        assert!(pairs.contains(&(hashes[0].clone(), communities[0])));
        assert!(pairs.contains(&(hashes[2].clone(), communities[1])));
        let (hash, community) = &pairs[1];
        assert_eq!(
            db.user_media_communities(Scope::Fleet, &candidates, (hash, *community))
                .await
                .unwrap(),
            pairs[2..]
        );
        // Retained upload history continues to support retries.
        assert!(db
            .user_media_candidates(Scope::Fleet, &keys, "", 500)
            .await
            .unwrap()
            .contains(&(hashes[0].clone(), false)));
        assert!(db
            .remove_user_media_uploader(
                Scope::Fleet,
                &UserDeletionTargets {
                    human: "invalid".into(),
                    agents: vec![]
                },
                &hashes[0]
            )
            .await
            .is_err());
    }
}

#[cfg(test)]
#[path = "media_query_plan_postgres_tests.rs"]
mod query_plan_postgres_tests;

#[cfg(test)]
#[path = "media_ownership_postgres_tests.rs"]
mod ownership_postgres_tests;
