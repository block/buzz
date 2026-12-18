//! Community-managed NIP-FI grants and the operator-controlled switch.

use buzz_core::nip_fi::{MAX_COMMAND_AGE_SECONDS, VIRTUAL_ISSUER_PREFIX};
use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use sqlx::{PgConnection, Row};

use crate::observability::{acquire_writer, WriterOperation};
use crate::{begin_community_write_transaction, Db, DbError, Result, Scope};

fn issuer_for_host(host: &str) -> String {
    format!("{VIRTUAL_ISSUER_PREFIX}https://{host}")
}

/// The signer or delegating owner and generation captured at admission.
#[derive(Clone, Copy, Debug)]
pub struct VirtualGrant {
    /// Key on the community allowlist.
    pub principal: [u8; 32],
    /// Grant incarnation, never reused after removal.
    pub generation: i64,
}

impl VirtualGrant {
    /// Hold the grant through the caller's commit, or refuse a stale admission.
    pub async fn lock_current(self, tx: &mut crate::CommunityTx) -> Result<bool> {
        let community = tx.community();
        virtual_grant_is_current(tx.conn(), community, &self.principal, self.generation).await
    }
}

/// A grant retired by a committed list change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetiredGrant {
    /// The virtual issuer of the affected community.
    pub issuer: String,
    /// The removed signer or delegating owner.
    pub pubkey: [u8; 32],
    /// Only sockets admitted under this generation may be closed.
    pub generation: i64,
}

/// Every grant of one virtual issuer retired by an operator disable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetiredIssuer {
    /// The virtual issuer of the disabled community.
    pub issuer: String,
    /// The highest generation retired. Generations come from one global
    /// sequence and re-enable allocates a fresh one, so every socket of this
    /// issuer at or below it is stale.
    pub through: i64,
}

/// The committed operator switch and the grants it retired.
#[derive(Clone, Debug)]
pub struct AllowlistSwitch {
    /// The new value of the switch.
    pub enabled: bool,
    /// Set when a disable retired at least one active grant.
    pub retired: Option<RetiredIssuer>,
}

/// The actor's roster role observed in the allowlist mutation transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NipFiAllowlistRole {
    /// The community owner.
    Owner,
    /// A community administrator.
    Admin,
    /// A community member without administration authority.
    Member,
    /// The actor has no roster entry in the serving community.
    Nonmember,
}

/// A scoped roster administrator's signed command outcome.
pub enum NipFiAllowlistMutation {
    /// The command was consumed and any requested change committed.
    Applied {
        /// A removed grant, if the key was active.
        retired: Option<RetiredGrant>,
    },
    /// The actor does not have community roster authority.
    Denied,
    /// The operator switch is off.
    Disabled,
    /// This command event was previously consumed.
    Replayed,
    /// The signed command fell outside its freshness window.
    Expired,
    /// Adding a new key would exceed [`MAX_NIP_FI_ALLOWLIST_ENTRIES`]. The
    /// command is not consumed.
    Full,
}

/// Most keys one community allowlist may hold. Bounds the list read, the
/// management response and a disable's single transaction.
pub const MAX_NIP_FI_ALLOWLIST_ENTRIES: i64 = 4096;

fn key_bytes(key: Vec<u8>) -> Result<[u8; 32]> {
    key.try_into()
        .map_err(|_| DbError::InvalidData("virtual grant key must be 32 bytes".into()))
}

async fn next_generation(conn: &mut PgConnection) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT nextval('nip_fi_virtual_grant_generation')")
            .fetch_one(conn)
            .await?,
    )
}

/// Compare the captured generation in the caller's transaction. An inactive
/// entry has a null generation. Locks the grant row itself, so deferred
/// acceptance and release serialize with removal and disablement on it.
pub async fn virtual_grant_is_current(
    conn: &mut PgConnection,
    community: CommunityId,
    pubkey: &[u8; 32],
    generation: i64,
) -> Result<bool> {
    let current: Option<i64> = sqlx::query_scalar(
        "SELECT g.generation FROM nip_fi_virtual_grants g
         WHERE g.community_id = $1 AND g.pubkey = $2 AND g.generation IS NOT NULL
           AND EXISTS (SELECT 1 FROM communities c WHERE c.id = $1
               AND c.archived_at IS NULL AND c.deleted_at IS NULL AND c.deletion_state = 'active')
         FOR SHARE",
    )
    .bind(*community.as_uuid())
    .bind(pubkey.as_slice())
    .fetch_optional(conn)
    .await?;
    Ok(current == Some(generation))
}

/// One primary snapshot of a virtual principal and its Client eligibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveGrant {
    /// Current generation of the allowlisted principal.
    pub generation: i64,
    /// Whether that principal has a recorded owner in this community.
    pub has_owner: bool,
}

impl Db {
    /// The active generation of a virtual signer's or delegating owner's
    /// grant in the scope's community.
    #[datastore_span(name = "nip_fi_virtual_grant", system = "postgresql")]
    pub async fn nip_fi_virtual_grant(
        &self,
        scope: Scope,
        pubkey: &[u8; 32],
    ) -> Result<Option<i64>> {
        let community_id = *scope.home_key()?.as_uuid();
        let mut conn = crate::runtime::request_deadline::acquire_read(
            &self.pool,
            WriterOperation::Authorization,
        )
        .await?;
        Ok(sqlx::query_scalar(
            "SELECT g.generation FROM nip_fi_virtual_grants g
             WHERE g.community_id = $1 AND g.pubkey = $2 AND g.generation IS NOT NULL
               AND EXISTS (SELECT 1 FROM communities c WHERE c.id = $1
                   AND c.archived_at IS NULL AND c.deleted_at IS NULL AND c.deletion_state = 'active')",
        )
        .bind(community_id)
        .bind(pubkey.as_slice())
        .fetch_optional(&mut *conn)
        .await?)
    }

    /// Check a live session's captured grant.
    pub async fn nip_fi_virtual_grant_current(
        &self,
        scope: Scope,
        pubkey: &[u8; 32],
        generation: i64,
    ) -> Result<bool> {
        Ok(self.nip_fi_virtual_grant(scope, pubkey).await? == Some(generation))
    }

    /// Active grant generations for a batch of principals in the scope's
    /// community, returned with ownership from the same statement. Used by the relay's
    /// zero-TTL virtual-grant batcher to coalesce concurrent live checks into
    /// one primary-database read per community.
    #[datastore_span(name = "nip_fi_virtual_grants_batch", system = "postgresql")]
    pub async fn nip_fi_virtual_grants_batch(
        &self,
        scope: Scope,
        pubkeys: &[[u8; 32]],
    ) -> Result<Vec<([u8; 32], LiveGrant)>> {
        if pubkeys.is_empty() {
            return Ok(Vec::new());
        }
        let community_id = *scope.home_key()?.as_uuid();
        let keys: Vec<Vec<u8>> = pubkeys.iter().map(|key| key.to_vec()).collect();
        let mut conn = acquire_writer(&self.pool, WriterOperation::Authorization).await?;
        let rows: Vec<(Vec<u8>, i64, bool)> = sqlx::query_as(
            "SELECT g.pubkey, g.generation, EXISTS (
                 SELECT 1 FROM users u WHERE u.community_id = g.community_id
                   AND u.pubkey = g.pubkey AND u.agent_owner_pubkey IS NOT NULL
             ) FROM nip_fi_virtual_grants g
             WHERE g.community_id = $1 AND g.pubkey = ANY($2) AND g.generation IS NOT NULL
               AND EXISTS (SELECT 1 FROM communities c WHERE c.id = $1
                   AND c.archived_at IS NULL AND c.deleted_at IS NULL AND c.deletion_state = 'active')",
        )
        .bind(community_id)
        .bind(&keys)
        .fetch_all(&mut *conn)
        .await?;
        rows.into_iter()
            .map(|(key, generation, has_owner)| {
                Ok((
                    key_bytes(key)?,
                    LiveGrant {
                        generation,
                        has_owner,
                    },
                ))
            })
            .collect()
    }

    /// A virtual sign-in's one read: `None` unless the switch is on for the
    /// caller's exact community/host pair, else the active generation of
    /// `candidate`'s grant (`None` for an unlisted candidate). Without a
    /// candidate, only a nonempty list can supply a virtual-only community.
    /// This preserves the JWT resolver's response before the first grant.
    pub async fn nip_fi_virtual_candidate(
        &self,
        scope: Scope,
        expected_host: &str,
        candidate: Option<&[u8; 32]>,
    ) -> Result<Option<Option<i64>>> {
        let community_id = *scope.home_key()?.as_uuid();
        let mut conn = crate::runtime::request_deadline::acquire_read(
            &self.pool,
            WriterOperation::Authorization,
        )
        .await?;
        let row: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT (SELECT g.generation FROM nip_fi_virtual_grants g
                     WHERE g.community_id = $1 AND g.pubkey = $3 AND g.generation IS NOT NULL)
             FROM communities WHERE id = $1 AND host = $2 AND nip_fi_allowlist_enabled
               AND ($3 IS NOT NULL OR EXISTS (
                   SELECT 1 FROM nip_fi_virtual_grants g
                   WHERE g.community_id = $1 AND g.generation IS NOT NULL))
               AND archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active'",
        )
        .bind(community_id)
        .bind(expected_host)
        .bind(candidate.map(<[u8; 32]>::as_slice))
        .fetch_optional(&mut *conn)
        .await?;
        Ok(row)
    }

    /// Delete up to `limit` expired allowlist command receipts in any
    /// community, including ones whose list never changes again.
    #[datastore_span(name = "prune_expired_nip_fi_virtual_replays", system = "postgresql")]
    pub async fn prune_expired_nip_fi_virtual_replays(&self, limit: i64) -> Result<u64> {
        if limit <= 0 {
            return Ok(0);
        }
        let mut conn = acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        // scope-lint: fleet: the single-leader pruner removes expired receipts across communities; each row lives minutes.
        let deleted = sqlx::query(
            "DELETE FROM nip_fi_virtual_replays
             WHERE ctid IN (
                 SELECT ctid FROM nip_fi_virtual_replays
                 WHERE expires_at < floor(extract(epoch FROM clock_timestamp()))::bigint
                 LIMIT $1
                 FOR UPDATE SKIP LOCKED
             )",
        )
        .bind(limit)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        Ok(deleted)
    }

    /// Count active communities with the virtual allowlist switch enabled and
    /// rows in `nip_fi_virtual_grants`. Used by conformance-only breakpoint
    /// startup to refuse an armed run against pre-existing history.
    pub async fn nip_fi_virtual_state_counts(&self) -> Result<(i64, i64)> {
        let mut conn = acquire_writer(&self.pool, WriterOperation::Authorization).await?;
        // scope-lint: fleet: conformance startup verifies the whole database starts empty of virtual grants.
        let (enabled, grants): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM communities
                     WHERE nip_fi_allowlist_enabled AND archived_at IS NULL
                       AND deleted_at IS NULL AND deletion_state = 'active'),
                    (SELECT COUNT(*) FROM nip_fi_virtual_grants)",
        )
        .fetch_one(&mut *conn)
        .await?;
        Ok((enabled, grants))
    }

    /// Reconcile the pod's distinct local grants in one indexed batch.
    pub async fn withdrawn_virtual_grants(
        &self,
        local: &std::collections::HashSet<(String, [u8; 32], i64)>,
    ) -> Result<Vec<RetiredGrant>> {
        let mut hosts = Vec::with_capacity(local.len());
        let mut keys = Vec::with_capacity(local.len());
        let mut generations = Vec::with_capacity(local.len());
        let prefix = format!("{VIRTUAL_ISSUER_PREFIX}https://");
        for (issuer, key, generation) in local {
            hosts.push(
                issuer
                    .strip_prefix(&prefix)
                    .ok_or_else(|| DbError::InvalidData("invalid virtual issuer".into()))?,
            );
            keys.push(key.as_slice());
            generations.push(*generation);
        }
        let mut conn = acquire_writer(&self.pool, WriterOperation::Authorization).await?;
        // scope-lint: fleet: only exact host, key and generation triples held on this pod.
        let rows: Vec<(String, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT s.host, s.pubkey, s.generation
             FROM unnest($1::text[], $2::bytea[], $3::bigint[]) s(host, pubkey, generation)
             WHERE NOT EXISTS (
                 SELECT 1 FROM communities c
                 JOIN nip_fi_virtual_grants g ON g.community_id = c.id
                 WHERE lower(c.host) = lower(s.host) AND c.host = s.host
                   AND g.pubkey = s.pubkey AND g.generation = s.generation
                   AND c.archived_at IS NULL AND c.deleted_at IS NULL AND c.deletion_state = 'active'
             )",
        )
        .bind(hosts)
        .bind(keys)
        .bind(generations)
        .fetch_all(&mut *conn)
        .await?;
        rows.into_iter()
            .map(|(host, key, generation)| {
                Ok(RetiredGrant {
                    issuer: issuer_for_host(&host),
                    pubkey: key_bytes(key)?,
                    generation,
                })
            })
            .collect()
    }

    /// Read the switch only for the caller's exact community/host pair.
    pub async fn nip_fi_allowlist_enabled(
        &self,
        scope: Scope,
        expected_host: &str,
    ) -> Result<Option<bool>> {
        let community_id = *scope.home_key()?.as_uuid();
        let mut conn = acquire_writer(&self.pool, WriterOperation::Authorization).await?;
        Ok(sqlx::query_scalar(concat!(
            "SELECT nip_fi_allowlist_enabled FROM communities WHERE id = $1 AND host = $2 AND ",
            "archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active'",
        ))
        .bind(community_id)
        .bind(expected_host)
        .fetch_optional(&mut *conn)
        .await?)
    }

    /// Update the operator switch, preserving entries and retiring their
    /// active generations on disable. Re-enable allocates a fresh generation.
    pub async fn set_nip_fi_allowlist_enabled(
        &self,
        scope: Scope,
        expected_host: &str,
        enabled: bool,
    ) -> Result<Option<AllowlistSwitch>> {
        scope.home_key()?;
        let connection = acquire_writer(&self.pool, WriterOperation::Authorization).await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        crate::store::operator_commands::require_single_signer(&mut tx).await?;
        let switch = self
            .set_nip_fi_allowlist_enabled_in_transaction(&mut tx, scope, expected_host, enabled)
            .await?;
        if switch.is_some() {
            tx.commit().await?;
        }
        Ok(switch)
    }

    /// [`Self::set_nip_fi_allowlist_enabled`] on `tx`, which the caller
    /// commits (with an operator command's receipt).
    pub async fn set_nip_fi_allowlist_enabled_in_transaction(
        &self,
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        scope: Scope,
        expected_host: &str,
        enabled: bool,
    ) -> Result<Option<AllowlistSwitch>> {
        let community = scope.home_key()?;
        let community_id = *community.as_uuid();
        crate::deletion::DeletionStore::new(self.pool.clone())
            .guard_transaction(tx, community)
            .await?;
        let Some(row) = sqlx::query(
            "SELECT nip_fi_allowlist_enabled FROM communities
             WHERE id = $1 AND host = $2
               AND archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active'
             FOR NO KEY UPDATE",
        )
        .bind(community_id)
        .bind(expected_host)
        .fetch_optional(&mut **tx)
        .await?
        else {
            return Ok(None);
        };
        let previous: bool = row.try_get("nip_fi_allowlist_enabled")?;
        if previous == enabled {
            return Ok(Some(AllowlistSwitch {
                enabled,
                retired: None,
            }));
        }
        let mut retired = None;
        let generation = if enabled {
            Some(next_generation(&mut **tx).await?)
        } else {
            let generations: Vec<i64> = sqlx::query_scalar(
                "SELECT generation FROM nip_fi_virtual_grants
                 WHERE community_id = $1 AND generation IS NOT NULL FOR UPDATE",
            )
            .bind(community_id)
            .fetch_all(&mut **tx)
            .await?;
            retired = generations.into_iter().max().map(|through| RetiredIssuer {
                issuer: issuer_for_host(expected_host),
                through,
            });
            None
        };

        sqlx::query("UPDATE nip_fi_virtual_grants SET generation = $2 WHERE community_id = $1")
            .bind(community_id)
            .bind(generation)
            .execute(&mut **tx)
            .await?;
        let updated = sqlx::query(
            "UPDATE communities SET nip_fi_allowlist_enabled = $2
             WHERE id = $1 AND host = $3
               AND archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active'",
        )
        .bind(community_id)
        .bind(enabled)
        .bind(expected_host)
        .execute(&mut **tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Ok(None);
        }
        Ok(Some(AllowlistSwitch { enabled, retired }))
    }

    /// Read the list and switch from one snapshot, only for an owner or admin.
    pub async fn read_nip_fi_allowlist(
        &self,
        scope: Scope,
        actor: &[u8; 32],
    ) -> Result<Option<(bool, Vec<[u8; 32]>)>> {
        let community_id = *scope.home_key()?.as_uuid();
        let mut conn = acquire_writer(&self.pool, WriterOperation::Authorization).await?;
        let row: Option<(bool, Vec<Vec<u8>>)> = sqlx::query_as(
            "SELECT nip_fi_allowlist_enabled,
                ARRAY(SELECT pubkey FROM nip_fi_virtual_grants WHERE community_id = $1 ORDER BY pubkey)
             FROM communities WHERE id = $1
               AND archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active'
               AND EXISTS (SELECT 1 FROM relay_members WHERE community_id = $1
                           AND pubkey = $2 AND role IN ('owner', 'admin'))",
        )
        .bind(community_id)
        .bind(hex::encode(actor))
        .fetch_optional(&mut *conn).await?;
        row.map(|(enabled, keys)| {
            Ok((
                enabled,
                keys.into_iter().map(key_bytes).collect::<Result<_>>()?,
            ))
        })
        .transpose()
    }

    /// Consume a signed command and edit one community's list atomically.
    /// The community row serializes switches and edits. A row lock on the
    /// actor's membership keeps the roster decision current through commit.
    pub async fn mutate_nip_fi_allowlist(
        &self,
        scope: Scope,
        actor: &[u8; 32],
        target: &[u8; 32],
        event_id: &[u8; 32],
        event_time_secs: u64,
        add: bool,
    ) -> Result<(NipFiAllowlistRole, NipFiAllowlistMutation)> {
        let community = scope.home_key()?;
        let community_id = *community.as_uuid();
        let mut tx = begin_community_write_transaction(
            &self.pool,
            community,
            WriterOperation::Authorization,
        )
        .await?;
        let row: Option<(String, bool)> = sqlx::query_as(
            "SELECT host, nip_fi_allowlist_enabled FROM communities
             WHERE id = $1 AND archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active'
             FOR NO KEY UPDATE",
        )
        .bind(community_id)
        .fetch_optional(tx.conn()).await?;
        let Some((host, enabled)) = row else {
            return Ok((
                NipFiAllowlistRole::Nonmember,
                NipFiAllowlistMutation::Denied,
            ));
        };
        let role: Option<String> = sqlx::query_scalar(
            "SELECT role FROM relay_members WHERE community_id = $1 AND pubkey = $2 FOR SHARE",
        )
        .bind(community_id)
        .bind(hex::encode(actor))
        .fetch_optional(tx.conn())
        .await?;
        let role = match role.as_deref() {
            Some("owner") => NipFiAllowlistRole::Owner,
            Some("admin") => NipFiAllowlistRole::Admin,
            Some("member") => NipFiAllowlistRole::Member,
            None => NipFiAllowlistRole::Nonmember,
            Some(_) => return Err(DbError::InvalidData("invalid community roster role".into())),
        };
        if !matches!(role, NipFiAllowlistRole::Owner | NipFiAllowlistRole::Admin) {
            return Ok((role, NipFiAllowlistMutation::Denied));
        }
        if !enabled {
            return Ok((role, NipFiAllowlistMutation::Disabled));
        }

        // Recheck freshness after locking, so a command delayed past the
        // replay horizon cannot mutate the list. Keep its receipt through the
        // end of the signed command's validity window.
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(tx.conn())
                .await?;
        let Ok(event_time) = i64::try_from(event_time_secs) else {
            return Ok((role, NipFiAllowlistMutation::Expired));
        };
        if now.abs_diff(event_time) > MAX_COMMAND_AGE_SECONDS {
            return Ok((role, NipFiAllowlistMutation::Expired));
        }
        sqlx::query(
            "DELETE FROM nip_fi_virtual_replays WHERE community_id = $1 AND expires_at < $2",
        )
        .bind(community_id)
        .bind(now)
        .execute(tx.conn())
        .await?;
        let receipt = sqlx::query(
            "INSERT INTO nip_fi_virtual_replays (community_id, event_id, expires_at)
             VALUES ($1, $2, $3) ON CONFLICT (community_id, event_id) DO NOTHING",
        )
        .bind(community_id)
        .bind(event_id.as_slice())
        .bind(event_time + MAX_COMMAND_AGE_SECONDS as i64)
        .execute(tx.conn())
        .await?;
        if receipt.rows_affected() == 0 {
            return Ok((role, NipFiAllowlistMutation::Replayed));
        }

        let retired = if add {
            // The community row lock serializes list changes, so the count
            // holds through commit. Re-adding a listed key stays a no-op.
            let (entries, listed): (i64, bool) = sqlx::query_as(
                "SELECT count(*), coalesce(bool_or(pubkey = $2), false)
                 FROM nip_fi_virtual_grants WHERE community_id = $1",
            )
            .bind(community_id)
            .bind(target.as_slice())
            .fetch_one(tx.conn())
            .await?;
            if !listed && entries >= MAX_NIP_FI_ALLOWLIST_ENTRIES {
                // Dropping the transaction also returns the replay receipt.
                return Ok((role, NipFiAllowlistMutation::Full));
            }
            let generation = next_generation(tx.conn()).await?;
            sqlx::query(
                "INSERT INTO nip_fi_virtual_grants (community_id, pubkey, generation)
                 VALUES ($1, $2, $3) ON CONFLICT (community_id, pubkey) DO NOTHING",
            )
            .bind(community_id)
            .bind(target.as_slice())
            .bind(generation)
            .execute(tx.conn())
            .await?;
            None
        } else {
            let generation: Option<i64> = sqlx::query_scalar(
                "DELETE FROM nip_fi_virtual_grants WHERE community_id = $1 AND pubkey = $2
                 RETURNING generation",
            )
            .bind(community_id)
            .bind(target.as_slice())
            .fetch_optional(tx.conn())
            .await?;
            generation.map(|generation| RetiredGrant {
                issuer: issuer_for_host(&host),
                pubkey: *target,
                generation,
            })
        };
        tx.commit().await?;
        Ok((role, NipFiAllowlistMutation::Applied { retired }))
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use chrono::Utc;
    use nostr::Keys;
    use uuid::Uuid;

    async fn connect() -> Db {
        Db::from_pool(
            sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .unwrap(),
        )
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn switch_and_roster_authority_fence_each_retired_generation() {
        check_grant_lifecycle(&connect().await).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_schema_switch_and_roster_authority_fence_each_retired_generation() {
        let db = connect().await;
        db.migrate().await.unwrap();
        check_grant_lifecycle(&db).await;
    }

    /// A full list refuses a new key without consuming the command, still
    /// accepts a listed key and a removal, and takes the new key once a
    /// slot frees.
    /// Mutation: dropping the cap check applies the add past the limit.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn full_allowlist_refuses_new_keys_without_consuming_the_command() {
        use crate::CreateCommunityWithOwnerResult::Created;
        use NipFiAllowlistMutation::{Applied, Full};

        let db = connect().await;
        let owner = Keys::generate().public_key();
        let relay_keys = Keys::generate();
        let host = format!("fi-full-{}.example.org", Uuid::new_v4());
        let Created(community) = db
            .create_community_with_owner(Scope::Fleet, &host, &owner.to_hex(), &relay_keys)
            .await
            .unwrap()
            .outcome
        else {
            panic!("new community should be created");
        };
        let scope = Scope::Home(community.id);
        db.set_nip_fi_allowlist_enabled(scope.clone(), &host, true)
            .await
            .unwrap()
            .unwrap();
        sqlx::query(
            "INSERT INTO nip_fi_virtual_grants (community_id, pubkey, generation)
             SELECT $1, sha256(int8send(i)), nextval('nip_fi_virtual_grant_generation')
             FROM generate_series(1, $2) AS i",
        )
        .bind(community.id.as_uuid())
        .bind(MAX_NIP_FI_ALLOWLIST_ENTRIES)
        .execute(db.pool())
        .await
        .unwrap();
        let listed: Vec<u8> = sqlx::query_scalar("SELECT sha256(int8send(1::bigint))")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let listed = key_bytes(listed).unwrap();
        let fresh = [0xf5u8; 32];
        let now = Utc::now().timestamp() as u64;
        let apply = |target: [u8; 32], id: [u8; 32], add| {
            let scope = scope.clone();
            let db = &db;
            async move {
                db.mutate_nip_fi_allowlist(scope, owner.as_bytes(), &target, &id, now, add)
                    .await
                    .unwrap()
                    .1
            }
        };

        assert!(matches!(apply(fresh, [1; 32], true).await, Full));
        assert!(matches!(
            apply(listed, [2; 32], true).await,
            Applied { retired: None }
        ));
        assert!(matches!(
            apply(listed, [3; 32], false).await,
            Applied { retired: Some(_) }
        ));
        // The refused command was not consumed, so it now applies.
        assert!(matches!(
            apply(fresh, [1; 32], true).await,
            Applied { retired: None }
        ));
        assert!(matches!(apply(listed, [4; 32], true).await, Full));
        let (_, keys) = db
            .read_nip_fi_allowlist(scope, owner.as_bytes())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(keys.len() as i64, MAX_NIP_FI_ALLOWLIST_ENTRIES);
        assert!(keys.contains(&fresh));
    }

    async fn check_grant_lifecycle(db: &Db) {
        use crate::CreateCommunityWithOwnerResult::Created;
        use NipFiAllowlistMutation::*;
        use NipFiAllowlistRole::{Admin, Member, Nonmember, Owner};

        let owner = Keys::generate().public_key();
        let outsider = Keys::generate().public_key();
        let listed = Keys::generate().public_key();
        let member = Keys::generate().public_key();
        let admin = Keys::generate().public_key();
        let relay_keys = Keys::generate();
        let host = format!("fi-{}.example.org", Uuid::new_v4());
        let issuer = issuer_for_host(&host);
        let result = db
            .create_community_with_owner(Scope::Fleet, &host, &owner.to_hex(), &relay_keys)
            .await
            .unwrap();
        let Created(community) = result.outcome else {
            panic!("new community should be created");
        };
        let scope = Scope::Home(community.id);
        for (key, role) in [(member, "member"), (admin, "admin")] {
            assert!(
                db.add_relay_member(scope.clone(), &key.to_hex(), role, None, &relay_keys)
                    .await
                    .unwrap()
                    .outcome
            );
        }
        let now = Utc::now().timestamp() as u64;
        let apply = |actor, id, add| {
            db.mutate_nip_fi_allowlist(scope.clone(), actor, listed.as_bytes(), id, now, add)
        };

        assert_eq!(
            db.nip_fi_allowlist_enabled(scope.clone(), &host)
                .await
                .unwrap(),
            Some(false)
        );
        assert!(matches!(
            apply(owner.as_bytes(), &[1; 32], true).await.unwrap(),
            (Owner, Disabled)
        ));
        assert!(matches!(
            apply(member.as_bytes(), &[1; 32], false).await.unwrap(),
            (Member, Denied)
        ));
        assert!(matches!(
            apply(outsider.as_bytes(), &[1; 32], true).await.unwrap(),
            (Nonmember, Denied)
        ));
        assert!(db
            .set_nip_fi_allowlist_enabled(scope.clone(), "other.example.org", true)
            .await
            .unwrap()
            .is_none());
        assert!(
            db.set_nip_fi_allowlist_enabled(scope.clone(), &host, true)
                .await
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(matches!(
            apply(outsider.as_bytes(), &[2; 32], true).await.unwrap(),
            (Nonmember, Denied)
        ));
        assert!(matches!(
            apply(owner.as_bytes(), &[1; 32], true).await.unwrap(),
            (Owner, Applied { retired: None })
        ));
        let first = db
            .nip_fi_virtual_grant(scope.clone(), listed.as_bytes())
            .await
            .unwrap()
            .unwrap();
        // Multiple sockets can hold different generations of the same key.
        let local = std::collections::HashSet::from([
            (issuer.clone(), listed.to_bytes(), first),
            (issuer.clone(), listed.to_bytes(), first + 1),
        ]);
        assert_eq!(
            db.withdrawn_virtual_grants(&local).await.unwrap(),
            vec![RetiredGrant {
                issuer: issuer.clone(),
                pubkey: listed.to_bytes(),
                generation: first + 1,
            }]
        );
        // The admission read: the switch for this exact host, then only the
        // candidate's own grant.
        let candidate = |host: &str, key: Option<nostr::PublicKey>| {
            let (scope, host) = (scope.clone(), host.to_owned());
            async move {
                db.nip_fi_virtual_candidate(scope, &host, key.map(|k| k.to_bytes()).as_ref())
                    .await
                    .unwrap()
            }
        };
        assert_eq!(candidate(&host, Some(listed)).await, Some(Some(first)));
        assert_eq!(candidate(&host, Some(outsider)).await, Some(None));
        assert_eq!(candidate(&host, None).await, Some(None));
        assert_eq!(candidate("other.example.org", Some(listed)).await, None);

        let disabled = db
            .set_nip_fi_allowlist_enabled(scope.clone(), &host, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            disabled.retired,
            Some(RetiredIssuer {
                issuer: issuer.clone(),
                through: first,
            })
        );
        assert_eq!(
            db.nip_fi_virtual_grant(scope.clone(), listed.as_bytes())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            candidate(&host, Some(listed)).await,
            None,
            "a disabled switch trusts nobody"
        );
        assert_eq!(
            db.read_nip_fi_allowlist(scope.clone(), owner.as_bytes())
                .await
                .unwrap(),
            Some((false, vec![listed.to_bytes()]))
        );
        assert!(db
            .read_nip_fi_allowlist(scope.clone(), outsider.as_bytes())
            .await
            .unwrap()
            .is_none());

        db.set_nip_fi_allowlist_enabled(scope.clone(), &host, true)
            .await
            .unwrap()
            .unwrap();
        let second = db
            .nip_fi_virtual_grant(scope.clone(), listed.as_bytes())
            .await
            .unwrap()
            .unwrap();
        assert!(second > first);
        assert!(!db
            .nip_fi_virtual_grant_current(scope.clone(), listed.as_bytes(), first)
            .await
            .unwrap());

        let (
            Owner,
            Applied {
                retired: Some(removed),
            },
        ) = apply(owner.as_bytes(), &[3; 32], false).await.unwrap()
        else {
            panic!("removal must retire the active grant");
        };
        assert_eq!(removed.generation, second);
        assert!(matches!(
            apply(owner.as_bytes(), &[1; 32], true).await.unwrap(),
            (Owner, Replayed)
        ));
        assert_eq!(
            db.nip_fi_virtual_grant(scope.clone(), listed.as_bytes())
                .await
                .unwrap(),
            None
        );
        assert!(matches!(
            apply(admin.as_bytes(), &[4; 32], true).await.unwrap(),
            (Admin, Applied { retired: None })
        ));
        let third = db
            .nip_fi_virtual_grant(scope.clone(), listed.as_bytes())
            .await
            .unwrap()
            .unwrap();
        assert!(third > second);
        let mut conn = db.pool.acquire().await.unwrap();
        assert!(
            !virtual_grant_is_current(&mut conn, community.id, listed.as_bytes(), second)
                .await
                .unwrap()
        );
        assert!(
            virtual_grant_is_current(&mut conn, community.id, listed.as_bytes(), third)
                .await
                .unwrap()
        );
        assert_eq!(
            db.nip_fi_virtual_grants_batch(scope.clone(), &[])
                .await
                .unwrap(),
            Vec::new()
        );
        assert_eq!(
            db.nip_fi_virtual_grants_batch(
                scope.clone(),
                &[listed.to_bytes(), outsider.to_bytes()],
            )
            .await
            .unwrap(),
            vec![(
                listed.to_bytes(),
                LiveGrant {
                    generation: third,
                    has_owner: false
                }
            )]
        );
    }
}
