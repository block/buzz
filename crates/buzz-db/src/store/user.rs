//! User CRUD operations.

use crate::error::Result;
use crate::CommunityTx;
use crate::Db;
use crate::Scope;
use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use sqlx::PgPool;
use sqlx::Row;

/// A user's profile fields.
#[derive(Debug, Clone)]
pub struct UserProfile {
    /// Raw 32-byte compressed public key.
    pub pubkey: Vec<u8>,
    /// Human-readable display name chosen by the user.
    pub display_name: Option<String>,
    /// URL of the user's avatar image.
    pub avatar_url: Option<String>,
    /// Short bio or description provided by the user.
    pub about: Option<String>,
    /// NIP-05 identifier (user@domain).
    pub nip05_handle: Option<String>,
}

/// Lightweight user record returned from search.
#[derive(Debug, Clone)]
pub struct UserSearchProfile {
    /// Raw 32-byte compressed public key.
    pub pubkey: Vec<u8>,
    /// Human-readable display name chosen by the user.
    pub display_name: Option<String>,
    /// URL of the user's avatar image.
    pub avatar_url: Option<String>,
    /// NIP-05 identifier (user@domain).
    pub nip05_handle: Option<String>,
}

/// Ensure a user record exists for the given pubkey (upsert).
/// Creates with minimal fields if not present; no-op if already exists.
///
/// Returns `true` if a new row was inserted, `false` if the user already existed.
/// The `true` case is the reliable signal for "user was just registered" — used
/// by callers to increment `buzz_users_created_total`.
pub async fn ensure_user(pool: &PgPool, community_id: CommunityId, pubkey: &[u8]) -> Result<bool> {
    ensure_user_with_operation(
        pool,
        community_id,
        pubkey,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
}

async fn ensure_user_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
    operation: crate::observability::WriterOperation,
) -> Result<bool> {
    // Almost every call finds the user already registered. Answer that with
    // one read, so the hot path skips the admission round trips; no write
    // happens, so the fence contract is unaffected.
    let mut connection = crate::runtime::request_deadline::acquire_read(pool, operation).await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM users WHERE community_id = $1 AND pubkey = $2)",
    )
    .bind(community_id.as_uuid())
    .bind(pubkey)
    .fetch_one(&mut *connection)
    .await?;
    if exists {
        return Ok(false);
    }
    drop(connection);

    let mut tx = crate::begin_community_write_transaction(pool, community_id, operation).await?;
    crate::runtime::request_deadline::limit(tx.conn()).await?;
    let result = sqlx::query(
        r#"
        INSERT INTO users (community_id, pubkey)
        VALUES ($1, $2)
        ON CONFLICT DO NOTHING
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(pubkey)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

/// Get a single user record by pubkey.
pub async fn get_user(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
) -> Result<Option<UserProfile>> {
    let row = sqlx::query_as::<
        _,
        (
            Vec<u8>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ),
    >(
        r#"
        SELECT pubkey, display_name, avatar_url, about, nip05_handle
        FROM users
        WHERE community_id = $1 AND pubkey = $2
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(pubkey)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(
        |(pubkey, display_name, avatar_url, about, nip05_handle)| UserProfile {
            pubkey,
            display_name,
            avatar_url,
            about,
            nip05_handle,
        },
    ))
}

/// Update a user's profile fields (display_name, avatar_url, about, nip05_handle).
/// Only updates fields that are Some -- None fields are left unchanged.
/// At least one field must be Some, otherwise returns Ok(()) without touching the DB.
///
/// Empty strings are treated as "clear to NULL" -- this is important for kind:0
/// absolute-state semantics where absent fields must be cleared, and for the
/// `nip05_handle` column which has a UNIQUE constraint (multiple NULLs are allowed,
/// but multiple empty strings would violate uniqueness).
pub async fn update_user_profile(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
    display_name: Option<&str>,
    avatar_url: Option<&str>,
    about: Option<&str>,
    nip05_handle: Option<&str>,
) -> Result<()> {
    if display_name.is_none() && avatar_url.is_none() && about.is_none() && nip05_handle.is_none() {
        return Ok(());
    }

    // Helper: convert empty string to None (NULL in DB). This ensures UNIQUE
    // columns like nip05_handle don't collide on empty strings, and keeps
    // semantics clean: absent profile data is NULL, not "".
    fn empty_to_none(val: Option<&str>) -> Option<&str> {
        val.filter(|s| !s.is_empty())
    }

    // One static statement: each flag says whether its column changes, so a
    // `NULL` value (an empty string) can clear the column.
    let query = sqlx::query(
        "UPDATE users SET \
         display_name = CASE WHEN $1 THEN $2::text ELSE display_name END, \
         avatar_url = CASE WHEN $3 THEN $4::text ELSE avatar_url END, \
         about = CASE WHEN $5 THEN $6::text ELSE about END, \
         nip05_handle = CASE WHEN $7 THEN $8::text ELSE nip05_handle END \
         WHERE community_id = $9 AND pubkey = $10",
    )
    .bind(display_name.is_some())
    .bind(empty_to_none(display_name))
    .bind(avatar_url.is_some())
    .bind(empty_to_none(avatar_url))
    .bind(about.is_some())
    .bind(empty_to_none(about))
    .bind(nip05_handle.is_some())
    .bind(empty_to_none(nip05_handle))
    .bind(community_id.as_uuid())
    .bind(pubkey);
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    query.execute(tx.conn()).await?;
    tx.commit().await?;
    Ok(())
}

/// Look up a user by their full NIP-05 handle (exact match, case-insensitive).
/// Both `local_part` and `domain` must already be lowercased by the caller.
pub async fn get_user_by_nip05(
    pool: &PgPool,
    community_id: CommunityId,
    local_part: &str,
    domain: &str,
) -> Result<Option<UserProfile>> {
    let handle = format!("{}@{}", local_part, domain);
    let row = sqlx::query_as::<
        _,
        (
            Vec<u8>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ),
    >(
        r#"
        SELECT pubkey, display_name, avatar_url, about, nip05_handle
        FROM users
        WHERE community_id = $1 AND LOWER(nip05_handle) = LOWER($2)
        LIMIT 1
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(&handle)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(
        |(pubkey, display_name, avatar_url, about, nip05_handle)| UserProfile {
            pubkey,
            display_name,
            avatar_url,
            about,
            nip05_handle,
        },
    ))
}

/// Escape SQL LIKE metacharacters (`%`, `_`, `\`) so user input is treated
/// as literal text.  Used with `ESCAPE '\'` in the query.
///
/// Without this, a search query of `"%"` would match every row (full table
/// scan) and `"_"` would act as a single-character wildcard.
pub(crate) fn escape_like(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Search users by display name, NIP-05 handle, or pubkey prefix.
///
/// Empty queries return an empty vec and do not hit the database.
pub async fn search_users(
    pool: &PgPool,
    community_id: CommunityId,
    query: &str,
    limit: u32,
) -> Result<Vec<UserSearchProfile>> {
    let normalized = query.trim().to_lowercase();
    if normalized.is_empty() {
        return Ok(Vec::new());
    }

    let escaped = escape_like(&normalized);
    let contains_pattern = format!("%{escaped}%");
    let prefix_pattern = format!("{escaped}%");
    let limit = limit.clamp(1, 500) as i64;

    let rows = sqlx::query_as::<_, (Vec<u8>, Option<String>, Option<String>, Option<String>)>(
        r#"
        SELECT pubkey, display_name, avatar_url, nip05_handle
        FROM users
        WHERE community_id = $1
          AND (LOWER(COALESCE(display_name, '')) LIKE $2 ESCAPE '\'
           OR LOWER(COALESCE(nip05_handle, '')) LIKE $2 ESCAPE '\'
           OR LOWER(encode(pubkey, 'hex')) LIKE $2 ESCAPE '\')
        ORDER BY
            CASE
                WHEN LOWER(COALESCE(display_name, '')) = $3 THEN 0
                WHEN LOWER(COALESCE(nip05_handle, '')) = $3 THEN 1
                WHEN LOWER(encode(pubkey, 'hex')) = $3 THEN 2
                WHEN LOWER(COALESCE(display_name, '')) LIKE $4 ESCAPE '\' THEN 3
                WHEN LOWER(COALESCE(nip05_handle, '')) LIKE $4 ESCAPE '\' THEN 4
                WHEN LOWER(encode(pubkey, 'hex')) LIKE $4 ESCAPE '\' THEN 5
                ELSE 6
            END,
            COALESCE(NULLIF(display_name, ''), NULLIF(nip05_handle, ''), LOWER(encode(pubkey, 'hex')))
        LIMIT $5
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(&contains_pattern)
    .bind(&normalized)
    .bind(&prefix_pattern)
    .bind(limit)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(pubkey, display_name, avatar_url, nip05_handle)| UserSearchProfile {
                pubkey,
                display_name,
                avatar_url,
                nip05_handle,
            },
        )
        .collect())
}

/// Atomically set an agent user's owner, only if no owner is assigned yet.
///
/// The owner must already exist in the same community's users table; it is
/// checked (and locked `FOR KEY SHARE`) in the writing transaction.
///
/// Returns Ok(true) if ownership was set, Ok(false) if an owner already exists
/// (caller should check whether the existing owner matches). Returns
/// `DbError::NotFound` if the agent pubkey doesn't exist in the users table, or
/// if the agent has no owner yet and `owner_pubkey` doesn't exist there. An
/// agent that already has an owner returns `Ok(false)` without looking at
/// `owner_pubkey`.
pub async fn set_agent_owner(
    pool: &PgPool,
    community_id: CommunityId,
    agent_pubkey: &[u8],
    owner_pubkey: &[u8],
) -> Result<bool> {
    set_agent_owner_with_operation(
        pool,
        community_id,
        agent_pubkey,
        owner_pubkey,
        crate::observability::WriterOperation::EventWrite,
        None,
    )
    .await
}

async fn set_agent_owner_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    agent_pubkey: &[u8],
    owner_pubkey: &[u8],
    operation: crate::observability::WriterOperation,
    grant: Option<crate::nip_fi_virtual::VirtualGrant>,
) -> Result<bool> {
    let mut connection = crate::runtime::request_deadline::acquire_read(pool, operation).await?;
    // Ownership is first-write-wins and is never cleared by supported writers.
    // Already-linked agents are the common authorization path: avoid queuing
    // those read-only calls behind a community's claim/restriction transaction.
    let recorded: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(community_id.as_uuid())
    .bind(agent_pubkey)
    .fetch_optional(&mut *connection)
    .await?;
    match recorded {
        None => {
            return Err(crate::error::DbError::NotFound(
                "agent pubkey not found in users table".into(),
            ))
        }
        Some(Some(_)) => return Ok(false),
        Some(None) => {}
    }
    drop(connection);
    let mut tx = crate::begin_community_write_transaction(pool, community_id, operation).await?;
    crate::runtime::request_deadline::limit(tx.conn()).await?;
    crate::relay_invite::lock_admission(tx.conn(), community_id).await?;
    // Hold the captured grant until commit. Removal and disablement must
    // serialize with the first owner association and its reindexing.
    if let Some(grant) = grant {
        crate::runtime::request_deadline::limit(tx.conn()).await?;
        if !grant.lock_current(&mut tx).await? {
            return Err(crate::DbError::AccessDenied("retired virtual grant".into()));
        }
    }
    // After admission and any grant, lock the agent row, then the owner row. The agent
    // row is read `FOR NO KEY UPDATE` (the lock the UPDATE below takes), so the
    // outcomes below are decided on a row nothing else can change, and the
    // owner is checked before the UPDATE, so a missing owner is the `NotFound`
    // this function promises.
    crate::runtime::request_deadline::limit(tx.conn()).await?;
    let locked: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users \
         WHERE community_id = $1 AND pubkey = $2 FOR NO KEY UPDATE",
    )
    .bind(community_id.as_uuid())
    .bind(agent_pubkey)
    .fetch_optional(tx.conn())
    .await?;
    match locked {
        None => {
            return Err(crate::error::DbError::NotFound(
                "agent pubkey not found in users table".into(),
            ))
        }
        // Owner already set: not an error, and the proposed owner is not examined.
        Some(Some(_)) => {
            tx.commit().await?;
            return Ok(false);
        }
        Some(None) => {}
    }
    crate::runtime::request_deadline::limit(tx.conn()).await?;
    crate::store::reference_check::require_user(
        tx.conn(),
        community_id,
        owner_pubkey,
        "agent owner user",
    )
    .await?;
    crate::runtime::request_deadline::limit(tx.conn()).await?;
    let linked = write_agent_owner_in_transaction(&mut tx, agent_pubkey, owner_pubkey).await?;
    tx.commit().await?;
    Ok(linked)
}

/// Return `pubkey`'s stored agent owner, holding its row `FOR SHARE` until `tx`
/// ends so [`set_agent_owner`] cannot bind it meanwhile. A missing row is
/// created first: there would be nothing to lock.
///
/// Take it after any channel and virtual grant locks, as `set_agent_owner` does.
pub async fn lock_agent_owner_in_transaction(
    tx: &mut CommunityTx,
    pubkey: &[u8],
) -> Result<Option<Vec<u8>>> {
    let community_id = *tx.community().as_uuid();
    sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(community_id)
        .bind(pubkey)
        .execute(tx.conn())
        .await?;
    Ok(sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users \
         WHERE community_id = $1 AND pubkey = $2 FOR SHARE",
    )
    .bind(community_id)
    .bind(pubkey)
    .fetch_one(tx.conn())
    .await?)
}

/// Record an agent's first owner and its side effects under the admission lock.
/// Callers validate the claim and ensure both users exist before writing.
pub(super) async fn write_agent_owner_in_transaction(
    tx: &mut CommunityTx,
    agent_pubkey: &[u8],
    owner_pubkey: &[u8],
) -> Result<bool> {
    let community = tx.community();
    let updated = sqlx::query(
        "UPDATE users SET agent_owner_pubkey = $3 \
         WHERE community_id = $1 AND pubkey = $2 AND agent_owner_pubkey IS NULL",
    )
    .bind(community.as_uuid())
    .bind(agent_pubkey)
    .bind(owner_pubkey)
    .execute(tx.conn())
    .await?
    .rows_affected();
    if updated == 0 {
        return Ok(false);
    }
    // PostgreSQL restarts statement_timeout for every statement.
    crate::runtime::request_deadline::limit(tx.conn()).await?;
    crate::relay_invite::revoke_restricted_agent_invites(
        tx.conn(),
        community,
        agent_pubkey,
        owner_pubkey,
    )
    .await?;
    crate::search_outbox::enqueue_author_in_transaction(tx.conn(), community, agent_pubkey).await?;
    Ok(true)
}

/// Get the channel_add_policy and agent_owner_pubkey for a user.
/// Returns None if the pubkey is not in the users table.
/// Returns Some((policy_str, owner_bytes_or_none)) if found.
pub async fn get_agent_channel_policy(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
) -> Result<Option<(String, Option<Vec<u8>>)>> {
    let mut connection = crate::runtime::request_deadline::acquire_read(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let row = sqlx::query(
        r#"SELECT channel_add_policy::text AS channel_add_policy, agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2"#,
    )
    .bind(community_id.as_uuid())
    .bind(pubkey)
    .fetch_optional(&mut *connection)
    .await?;

    row.map(|r| -> Result<(String, Option<Vec<u8>>)> {
        let policy: String = r.try_get("channel_add_policy")?;
        let owner: Option<Vec<u8>> = r.try_get("agent_owner_pubkey").unwrap_or(None);
        Ok((policy, owner))
    })
    .transpose()
}

/// A user's `channel_add_policy`, and their `agent_owner_pubkey` if any.
pub type AgentChannelPolicy = (String, Option<Vec<u8>>);

/// [`get_agent_channel_policy`] for several pubkeys in one query. A pubkey
/// missing from the map is not in the users table.
pub async fn get_agent_channel_policies(
    pool: &PgPool,
    community_id: CommunityId,
    pubkeys: &[Vec<u8>],
) -> Result<std::collections::HashMap<Vec<u8>, AgentChannelPolicy>> {
    if pubkeys.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT pubkey, channel_add_policy::text AS channel_add_policy, agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = ANY($2)"#,
    )
    .bind(community_id.as_uuid())
    .bind(pubkeys)
    .fetch_all(&mut *connection)
    .await?;

    rows.into_iter()
        .map(|r| -> Result<(Vec<u8>, AgentChannelPolicy)> {
            let pubkey: Vec<u8> = r.try_get("pubkey")?;
            let policy: String = r.try_get("channel_add_policy")?;
            let owner: Option<Vec<u8>> = r.try_get("agent_owner_pubkey").unwrap_or(None);
            Ok((pubkey, (policy, owner)))
        })
        .collect()
}

/// List the agents whose `agent_owner_pubkey` is `owner_pubkey` in one community.
pub async fn list_agents_for_owner(
    pool: &PgPool,
    community_id: CommunityId,
    owner_pubkey: &[u8],
) -> Result<Vec<Vec<u8>>> {
    Ok(sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT pubkey FROM users WHERE community_id = $1 AND agent_owner_pubkey = $2",
    )
    .bind(community_id.as_uuid())
    .bind(owner_pubkey)
    .fetch_all(pool)
    .await?)
}

/// Of `candidates`, the agents whose `agent_owner_pubkey` is `owner_pubkey` in
/// one community.
pub async fn owned_agents_among(
    pool: &PgPool,
    community_id: CommunityId,
    owner_pubkey: &[u8],
    candidates: &[Vec<u8>],
) -> Result<Vec<Vec<u8>>> {
    Ok(sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT pubkey FROM users WHERE community_id = $1 AND agent_owner_pubkey = $2 AND pubkey = ANY($3)",
    )
    .bind(community_id.as_uuid())
    .bind(owner_pubkey)
    .bind(candidates)
    .fetch_all(pool)
    .await?)
}

/// Check whether `actor_pubkey` may remove `target_pubkey` from `channel_id`
/// because the channel is a DM, the target is an agent, and the actor is a
/// person: anyone in a DM may remove an agent from it. Channel type and
/// agent ownership never change once set, so the answer needs no lock.
pub async fn may_remove_agent_from_dm(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: uuid::Uuid,
    target_pubkey: &[u8],
    actor_pubkey: &[u8],
) -> Result<bool> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    Ok(sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (
            SELECT 1 FROM channels c
            JOIN users t ON t.community_id = c.community_id AND t.pubkey = $3
            WHERE c.community_id = $1 AND c.id = $2 AND c.channel_type = 'dm'
              AND t.agent_owner_pubkey IS NOT NULL
              AND NOT EXISTS (
                  SELECT 1 FROM users a
                  WHERE a.community_id = $1 AND a.pubkey = $4
                    AND a.agent_owner_pubkey IS NOT NULL
              )
        )"#,
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(target_pubkey)
    .bind(actor_pubkey)
    .fetch_one(&mut *connection)
    .await?)
}

/// Check whether `actor_pubkey` is the `agent_owner_pubkey` of `target_pubkey`.
/// Queries `agent_owner_pubkey` directly rather than going through
/// `get_agent_channel_policy`, which would fetch unrelated fields.
pub async fn is_agent_owner(
    pool: &PgPool,
    community_id: CommunityId,
    target_pubkey: &[u8],
    actor_pubkey: &[u8],
) -> Result<bool> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let row = sqlx::query_scalar::<_, bool>(
        "SELECT agent_owner_pubkey = $3 FROM users WHERE community_id = $1 AND pubkey = $2 AND agent_owner_pubkey IS NOT NULL",
    )
    .bind(community_id.as_uuid())
    .bind(target_pubkey)
    .bind(actor_pubkey)
    .fetch_optional(&mut *connection)
    .await?;
    Ok(row.unwrap_or(false))
}

/// Whether `actor_pubkey` is the agent `target_pubkey`'s recorded owner, and
/// whether the target is an active owner of `channel_id`. The role is a hint
/// for choosing locks; callers re-read it under the channel lock.
pub(crate) async fn agent_ownership_and_owner_role(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: uuid::Uuid,
    target_pubkey: &[u8],
    actor_pubkey: &[u8],
) -> Result<(bool, bool)> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let row = sqlx::query_as::<_, (bool, bool)>(
        "SELECT u.agent_owner_pubkey = $3, \
                EXISTS (SELECT 1 FROM channel_members cm \
                         WHERE cm.community_id = u.community_id AND cm.channel_id = $4 \
                           AND cm.pubkey = u.pubkey AND cm.role = 'owner' \
                           AND cm.removed_at IS NULL) \
           FROM users u \
          WHERE u.community_id = $1 AND u.pubkey = $2 AND u.agent_owner_pubkey IS NOT NULL",
    )
    .bind(community_id.as_uuid())
    .bind(target_pubkey)
    .bind(actor_pubkey)
    .bind(channel_id)
    .fetch_optional(&mut *connection)
    .await?;
    Ok(row.unwrap_or((false, false)))
}

/// Set the channel_add_policy for a user.
/// Returns an error if the pubkey is not found (rows_affected == 0).
/// Returns an error if `policy` is not one of the valid ENUM values.
pub async fn set_channel_add_policy(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
    policy: &str,
) -> Result<()> {
    if !matches!(policy, "anyone" | "owner_only" | "nobody") {
        return Err(crate::error::DbError::InvalidData(format!(
            "invalid channel_add_policy: {policy}"
        )));
    }
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let result = sqlx::query(
        r#"UPDATE users SET channel_add_policy = $1::channel_add_policy WHERE community_id = $2 AND pubkey = $3"#,
    )
    .bind(policy)
    .bind(community_id.as_uuid())
    .bind(pubkey)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    if result.rows_affected() == 0 {
        return Err(crate::error::DbError::NotFound(
            "pubkey not found in users table".into(),
        ));
    }
    Ok(())
}

impl Db {
    /// Ensure a user record exists (upsert).
    ///
    /// Returns `true` if a new row was inserted (first time), `false` if it
    /// already existed. Callers use the `true` return to increment
    /// `buzz_users_created_total`.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "ensure_user", system = "postgresql")]
    pub async fn ensure_user(&self, scope: Scope, pubkey: &[u8]) -> Result<bool> {
        let community_id = scope.home_key()?;
        crate::user::ensure_user(&self.pool, community_id, pubkey).await
    }

    /// Ensure a principal while materializing an authenticated NIP-OA
    /// authorization relationship.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "ensure_user_for_authorization", system = "postgresql")]
    pub async fn ensure_user_for_authorization(&self, scope: Scope, pubkey: &[u8]) -> Result<bool> {
        let community_id = scope.home_key()?;
        ensure_user_with_operation(
            &self.pool,
            community_id,
            pubkey,
            crate::observability::WriterOperation::Authorization,
        )
        .await
    }

    /// Get a single user record by pubkey.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "get_user", system = "postgresql")]
    pub async fn get_user(&self, scope: Scope, pubkey: &[u8]) -> Result<Option<UserProfile>> {
        let community_id = scope.home_key()?;
        crate::user::get_user(&self.pool, community_id, pubkey).await
    }

    /// Update a user's profile fields.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "update_user_profile", system = "postgresql")]
    pub async fn update_user_profile(
        &self,
        scope: Scope,
        pubkey: &[u8],
        display_name: Option<&str>,
        avatar_url: Option<&str>,
        about: Option<&str>,
        nip05_handle: Option<&str>,
    ) -> Result<()> {
        let community_id = scope.home_key()?;
        crate::user::update_user_profile(
            &self.pool,
            community_id,
            pubkey,
            display_name,
            avatar_url,
            about,
            nip05_handle,
        )
        .await
    }

    /// Look up a user by NIP-05 handle.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "get_user_by_nip05", system = "postgresql")]
    pub async fn get_user_by_nip05(
        &self,
        scope: Scope,
        local_part: &str,
        domain: &str,
    ) -> Result<Option<UserProfile>> {
        let community_id = scope.home_key()?;
        crate::user::get_user_by_nip05(&self.pool, community_id, local_part, domain).await
    }

    /// Search users by display name, NIP-05 handle, or pubkey prefix.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "search_users", system = "postgresql")]
    pub async fn search_users(
        &self,
        scope: Scope,
        query: &str,
        limit: u32,
    ) -> Result<Vec<UserSearchProfile>> {
        let community_id = scope.home_key()?;
        crate::user::search_users(&self.pool, community_id, query, limit).await
    }

    /// Atomically set agent owner — only if no owner is currently assigned.
    /// Returns Ok(true) if set, Ok(false) if an owner already exists.
    ///
    /// Scope: [`Scope::Home`]. A cross-scope write when it links an owner: it queues
    /// every searchable event the agent has authored, in any channel, for
    /// reindex.
    #[datastore_span(name = "set_agent_owner", system = "postgresql")]
    pub async fn set_agent_owner(
        &self,
        scope: Scope,
        agent_pubkey: &[u8],
        owner_pubkey: &[u8],
    ) -> Result<bool> {
        let community_id = scope.home_key()?;
        crate::user::set_agent_owner(&self.pool, community_id, agent_pubkey, owner_pubkey).await
    }

    /// Materialize an authenticated NIP-OA agent-owner relationship under
    /// authorization attribution.
    ///
    /// Scope: [`Scope::Home`]. A cross-scope write when it links an owner: it queues
    /// every searchable event the agent has authored, in any channel, for
    /// reindex.
    #[datastore_span(name = "set_agent_owner_for_authorization", system = "postgresql")]
    pub async fn set_agent_owner_for_authorization(
        &self,
        scope: Scope,
        agent_pubkey: &[u8],
        owner_pubkey: &[u8],
    ) -> Result<bool> {
        let community_id = scope.home_key()?;
        set_agent_owner_with_operation(
            &self.pool,
            community_id,
            agent_pubkey,
            owner_pubkey,
            crate::observability::WriterOperation::Authorization,
            None,
        )
        .await
    }

    /// Record the delegating owner only while its captured grant is current.
    /// Scope: [`Scope::Home`]. Like [`Self::set_agent_owner_for_authorization`],
    /// the first association also queues the agent's events for reindexing.
    #[datastore_span(name = "set_agent_owner_for_virtual_grant", system = "postgresql")]
    pub async fn set_agent_owner_for_virtual_grant(
        &self,
        scope: Scope,
        agent_pubkey: &[u8],
        grant: crate::nip_fi_virtual::VirtualGrant,
    ) -> Result<bool> {
        set_agent_owner_with_operation(
            &self.pool,
            scope.home_key()?,
            agent_pubkey,
            &grant.principal,
            crate::observability::WriterOperation::Authorization,
            Some(grant),
        )
        .await
    }

    /// Get the channel_add_policy and agent_owner_pubkey for a user.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "get_agent_channel_policy", system = "postgresql")]
    pub async fn get_agent_channel_policy(
        &self,
        scope: Scope,
        pubkey: &[u8],
    ) -> Result<Option<(String, Option<Vec<u8>>)>> {
        let community_id = scope.home_key()?;
        crate::user::get_agent_channel_policy(&self.pool, community_id, pubkey).await
    }

    /// [`Db::get_agent_channel_policy`] for several pubkeys in one query.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "get_agent_channel_policies", system = "postgresql")]
    pub async fn get_agent_channel_policies(
        &self,
        scope: Scope,
        pubkeys: &[Vec<u8>],
    ) -> Result<std::collections::HashMap<Vec<u8>, AgentChannelPolicy>> {
        let community_id = scope.home_key()?;
        crate::user::get_agent_channel_policies(&self.pool, community_id, pubkeys).await
    }

    /// List the agents owned by `owner_pubkey` in one community.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "list_agents_for_owner", system = "postgresql")]
    pub async fn list_agents_for_owner(
        &self,
        scope: Scope,
        owner_pubkey: &[u8],
    ) -> Result<Vec<Vec<u8>>> {
        let community_id = scope.home_key()?;
        crate::user::list_agents_for_owner(&self.pool, community_id, owner_pubkey).await
    }

    /// Of `candidates`, the agents owned by `owner_pubkey` in one community.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "owned_agents_among", system = "postgresql")]
    pub async fn owned_agents_among(
        &self,
        scope: Scope,
        owner_pubkey: &[u8],
        candidates: &[Vec<u8>],
    ) -> Result<Vec<Vec<u8>>> {
        let community_id = scope.home_key()?;
        crate::user::owned_agents_among(&self.pool, community_id, owner_pubkey, candidates).await
    }

    /// Check whether `actor_pubkey`, a person, may remove the agent
    /// `target_pubkey` from the DM the scope names.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "may_remove_agent_from_dm", system = "postgresql")]
    pub async fn may_remove_agent_from_dm(
        &self,
        scope: Scope,
        target_pubkey: &[u8],
        actor_pubkey: &[u8],
    ) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_key()?;
        crate::user::may_remove_agent_from_dm(
            &self.pool,
            community_id,
            channel_id,
            target_pubkey,
            actor_pubkey,
        )
        .await
    }

    /// Check whether `actor_pubkey` is the agent owner of `target_pubkey`.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "is_agent_owner", system = "postgresql")]
    pub async fn is_agent_owner(
        &self,
        scope: Scope,
        target_pubkey: &[u8],
        actor_pubkey: &[u8],
    ) -> Result<bool> {
        let community_id = scope.home_key()?;
        crate::user::is_agent_owner(&self.pool, community_id, target_pubkey, actor_pubkey).await
    }

    /// Set the channel_add_policy for a user.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "set_channel_add_policy", system = "postgresql")]
    pub async fn set_channel_add_policy(
        &self,
        scope: Scope,
        pubkey: &[u8],
        policy: &str,
    ) -> Result<()> {
        let community_id = scope.home_key()?;
        crate::user::set_channel_add_policy(&self.pool, community_id, pubkey, policy).await
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::Db;
    use nostr::Keys;

    async fn setup_db() -> Db {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test DB");
        Db::from_pool(pool)
    }

    fn random_pubkey() -> Vec<u8> {
        Keys::generate().public_key().to_bytes().to_vec()
    }

    async fn make_community(pool: &PgPool) -> CommunityId {
        let id = uuid::Uuid::new_v4();
        let host = format!("user-test-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(host)
            .execute(pool)
            .await
            .expect("insert test community");
        CommunityId::from_uuid(id)
    }

    /// Setting an agent owner then reading back the policy should return
    /// the default "anyone" policy and the owner pubkey.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_set_agent_owner_and_get_policy() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let agent_pk = random_pubkey();
        let owner_pk = random_pubkey();

        ensure_user(&db.pool, community, &agent_pk)
            .await
            .expect("ensure agent");
        ensure_user(&db.pool, community, &owner_pk)
            .await
            .expect("ensure owner");

        let was_set = set_agent_owner(&db.pool, community, &agent_pk, &owner_pk)
            .await
            .expect("set_agent_owner");
        assert!(was_set, "first set_agent_owner should return true");

        let result = get_agent_channel_policy(&db.pool, community, &agent_pk)
            .await
            .expect("get_agent_channel_policy");

        let (policy, owner) = result.expect("should return Some for known pubkey");
        assert_eq!(policy, "anyone", "default policy should be 'anyone'");
        assert_eq!(
            owner,
            Some(owner_pk),
            "owner pubkey should match what was set"
        );
    }

    /// set_channel_add_policy should persist each of the three valid policies.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_set_channel_add_policy() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let pk = random_pubkey();
        ensure_user(&db.pool, community, &pk)
            .await
            .expect("ensure user");

        // owner_only
        set_channel_add_policy(&db.pool, community, &pk, "owner_only")
            .await
            .expect("set owner_only");
        let (policy, owner) = get_agent_channel_policy(&db.pool, community, &pk)
            .await
            .expect("get policy")
            .expect("should be Some");
        assert_eq!(policy, "owner_only");
        assert!(owner.is_none(), "no owner was set");

        // nobody
        set_channel_add_policy(&db.pool, community, &pk, "nobody")
            .await
            .expect("set nobody");
        let (policy, owner) = get_agent_channel_policy(&db.pool, community, &pk)
            .await
            .expect("get policy")
            .expect("should be Some");
        assert_eq!(policy, "nobody");
        assert!(owner.is_none());

        // anyone (reset to default)
        set_channel_add_policy(&db.pool, community, &pk, "anyone")
            .await
            .expect("set anyone");
        let (policy, owner) = get_agent_channel_policy(&db.pool, community, &pk)
            .await
            .expect("get policy")
            .expect("should be Some");
        assert_eq!(policy, "anyone");
        assert!(owner.is_none());
    }

    /// get_agent_channel_policy should return None for a pubkey that has
    /// never been inserted into the users table.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_get_policy_unknown_pubkey() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let pk = random_pubkey();

        let result = get_agent_channel_policy(&db.pool, community, &pk)
            .await
            .expect("query should not error");

        assert!(result.is_none(), "unknown pubkey should return None");
    }

    /// set_agent_owner should return Err when the agent pubkey does not exist
    /// in the users table.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_set_agent_owner_nonexistent_agent() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let agent_pk = random_pubkey();
        let owner_pk = random_pubkey();

        // Only ensure the owner exists -- agent is intentionally absent.
        ensure_user(&db.pool, community, &owner_pk)
            .await
            .expect("ensure owner");

        let result = set_agent_owner(&db.pool, community, &agent_pk, &owner_pk).await;
        assert!(
            result.is_err(),
            "should error when agent pubkey is not in users table"
        );
    }

    /// set_agent_owner should return Ok(false) when the agent already has an owner.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_set_agent_owner_already_owned() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let agent_pk = random_pubkey();
        let owner1 = random_pubkey();
        let owner2 = random_pubkey();

        ensure_user(&db.pool, community, &agent_pk)
            .await
            .expect("ensure agent");
        ensure_user(&db.pool, community, &owner1)
            .await
            .expect("ensure owner1");
        ensure_user(&db.pool, community, &owner2)
            .await
            .expect("ensure owner2");

        let first = set_agent_owner(&db.pool, community, &agent_pk, &owner1)
            .await
            .expect("first set");
        assert!(first, "first set should succeed");

        let second = set_agent_owner(&db.pool, community, &agent_pk, &owner2)
            .await
            .expect("second set should not error");
        assert!(!second, "second set should return false (already owned)");

        // Verify original owner is preserved.
        let (_, owner) = get_agent_channel_policy(&db.pool, community, &agent_pk)
            .await
            .expect("get policy")
            .expect("should be Some");
        assert_eq!(owner, Some(owner1), "original owner should be preserved");
    }

    /// set_channel_add_policy should return Err when the pubkey does not exist
    /// in the users table (0 rows affected -> NotFound).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_set_channel_add_policy_nonexistent_user() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let pk = random_pubkey();

        let result = set_channel_add_policy(&db.pool, community, &pk, "nobody").await;
        assert!(
            result.is_err(),
            "should error when pubkey is not in users table"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_set_channel_add_policy_rejects_invalid() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let pubkey = nostr::Keys::generate().public_key().to_bytes().to_vec();
        ensure_user(&db.pool, community, &pubkey).await.unwrap();
        let result = set_channel_add_policy(&db.pool, community, &pubkey, "invalid_policy").await;
        assert!(result.is_err(), "should reject invalid policy value");
    }

    // Use the production `escape_like` function directly — no local mirror.
    use super::escape_like;

    #[test]
    fn like_escape_percent() {
        assert_eq!(escape_like("%"), "\\%");
        assert_eq!(escape_like("100%match"), "100\\%match");
    }

    #[test]
    fn like_escape_underscore() {
        assert_eq!(escape_like("_"), "\\_");
        assert_eq!(escape_like("a_b"), "a\\_b");
    }

    #[test]
    fn like_escape_backslash() {
        assert_eq!(escape_like("\\"), "\\\\");
        assert_eq!(escape_like("a\\b"), "a\\\\b");
    }

    #[test]
    fn like_escape_combined() {
        // All three metacharacters in one string
        assert_eq!(escape_like("%_\\"), "\\%\\_\\\\");
    }

    #[test]
    fn like_escape_normal_input_unchanged() {
        assert_eq!(escape_like("alice"), "alice");
        assert_eq!(escape_like("bob@example.com"), "bob@example.com");
        assert_eq!(escape_like(""), "");
    }

    /// A user with "owner_only" policy but no agent_owner_pubkey set should
    /// return Some(("owner_only", None)).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_owner_only_with_no_owner() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let pk = random_pubkey();
        ensure_user(&db.pool, community, &pk)
            .await
            .expect("ensure user");

        set_channel_add_policy(&db.pool, community, &pk, "owner_only")
            .await
            .expect("set owner_only");

        let result = get_agent_channel_policy(&db.pool, community, &pk)
            .await
            .expect("get policy")
            .expect("should be Some");

        assert_eq!(result.0, "owner_only");
        assert!(result.1.is_none(), "owner should be None when never set");
    }
    /// `update_user_profile` changes only the fields it is given, clears a
    /// field given as an empty string, and stays inside its community.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_update_user_profile_sets_clears_and_keeps_fields() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let other = make_community(&db.pool).await;
        let pk = random_pubkey();
        for community in [community, other] {
            ensure_user(&db.pool, community, &pk)
                .await
                .expect("ensure user");
        }

        update_user_profile(
            &db.pool,
            community,
            &pk,
            Some("Ada"),
            Some("https://example.org/a.png"),
            Some("about ada"),
            Some("ada@example.org"),
        )
        .await
        .expect("set every field");
        let profile = get_user(&db.pool, community, &pk)
            .await
            .expect("get user")
            .expect("user exists");
        assert_eq!(profile.display_name.as_deref(), Some("Ada"));
        assert_eq!(
            profile.avatar_url.as_deref(),
            Some("https://example.org/a.png")
        );
        assert_eq!(profile.about.as_deref(), Some("about ada"));
        assert_eq!(profile.nip05_handle.as_deref(), Some("ada@example.org"));

        // One field alone: the others keep their values.
        update_user_profile(&db.pool, community, &pk, Some("Ada L"), None, None, None)
            .await
            .expect("set one field");
        let profile = get_user(&db.pool, community, &pk)
            .await
            .expect("get user")
            .expect("user exists");
        assert_eq!(profile.display_name.as_deref(), Some("Ada L"));
        assert_eq!(profile.about.as_deref(), Some("about ada"));
        assert_eq!(profile.nip05_handle.as_deref(), Some("ada@example.org"));

        // An empty string clears its column to NULL and only that column.
        update_user_profile(&db.pool, community, &pk, None, Some(""), None, Some(""))
            .await
            .expect("clear two fields");
        let profile = get_user(&db.pool, community, &pk)
            .await
            .expect("get user")
            .expect("user exists");
        assert_eq!(profile.display_name.as_deref(), Some("Ada L"));
        assert_eq!(profile.avatar_url, None);
        assert_eq!(profile.about.as_deref(), Some("about ada"));
        assert_eq!(profile.nip05_handle, None);

        // No field is a no-op.
        update_user_profile(&db.pool, community, &pk, None, None, None, None)
            .await
            .expect("empty update");

        // The same pubkey in another community is not touched.
        let untouched = get_user(&db.pool, other, &pk)
            .await
            .expect("get user")
            .expect("user exists");
        assert_eq!(untouched.display_name, None);
        assert_eq!(untouched.about, None);
    }
}
