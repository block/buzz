use crate::observability::{acquire_writer, WriterOperation};
use crate::{Db, Result, Scope};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::types::Json;

/// A community agent profile linked to a verified owner on the current roster.
#[derive(Debug, Deserialize, Serialize)]
pub struct OwnerLinkedAgent {
    /// Hex-encoded agent public key.
    pub pubkey: String,
    /// Hex-encoded public key of the agent's verified owner.
    pub owner_pubkey: String,
    /// Display name from the agent's community profile, when set.
    pub display_name: Option<String>,
    /// When the community profile row was created.
    pub profile_created_at: DateTime<Utc>,
    /// When the community profile row was last updated.
    pub profile_updated_at: DateTime<Utc>,
}

impl Db {
    /// Read owner-linked agents visible to a current community owner or admin.
    ///
    /// A missing result means the actor is unauthorized. Open communities and
    /// communities without an owner-delegation mechanism return empty pages.
    /// The roster, both parties' current bans, virtual issuer policy and the
    /// page share one writer snapshot. The link is ownership evidence, not
    /// an authentication log.
    /// Scope: [`Scope::Home`].
    pub async fn list_owner_linked_agents(
        &self,
        scope: Scope,
        actor: &[u8],
        globally_members_only: bool,
        relay_delegation_enabled: bool,
        after: Option<&[u8]>,
        limit: i64,
    ) -> Result<Option<Vec<OwnerLinkedAgent>>> {
        let community = scope.home_key()?;
        let mut conn = acquire_writer(&self.pool, WriterOperation::Authorization).await?;
        let rows: Option<Json<Vec<OwnerLinkedAgent>>> = sqlx::query_scalar(
            r#"
            WITH authority AS (
                SELECT c.require_relay_membership OR $3 AS members_only,
                       c.nip_fi_allowlist_enabled
                FROM communities c
                JOIN relay_members actor
                  ON actor.community_id = $1 AND actor.pubkey = encode($2, 'hex')
                LEFT JOIN users actor_profile
                  ON actor_profile.community_id = $1 AND actor_profile.pubkey = $2
                WHERE c.id = $1 AND c.archived_at IS NULL
                  AND c.deleted_at IS NULL AND c.deletion_state = 'active'
                  AND actor.role IN ('owner', 'admin')
                  AND actor_profile.deactivated_at IS NULL
                  AND NOT EXISTS (
                    SELECT 1 FROM community_bans ban
                    WHERE ban.community_id = $1
                      AND ban.pubkey IN ($2, actor_profile.agent_owner_pubkey)
                      AND ban.banned
                      AND (ban.ban_expires_at IS NULL OR ban.ban_expires_at > now())
                  )
            )
            SELECT COALESCE((
                SELECT jsonb_agg(to_jsonb(page) ORDER BY page.pubkey COLLATE "C")
                FROM (
                    SELECT encode(agent.pubkey, 'hex') AS pubkey,
                           encode(agent.agent_owner_pubkey, 'hex') AS owner_pubkey,
                           agent.display_name,
                           agent.created_at AS profile_created_at,
                           agent.updated_at AS profile_updated_at
                    FROM users agent
                    JOIN relay_members owner
                      ON owner.community_id = agent.community_id
                     AND owner.pubkey = encode(agent.agent_owner_pubkey, 'hex')
                    JOIN users owner_profile
                      ON owner_profile.community_id = agent.community_id
                     AND owner_profile.pubkey = agent.agent_owner_pubkey
                    WHERE authority.members_only AND agent.community_id = $1
                      AND ($6 OR (authority.nip_fi_allowlist_enabled AND EXISTS (
                          SELECT 1 FROM nip_fi_virtual_grants vg
                          WHERE vg.community_id = $1 AND vg.pubkey = agent.agent_owner_pubkey
                            AND vg.generation IS NOT NULL
                      )))
                      AND agent.deactivated_at IS NULL AND owner_profile.deactivated_at IS NULL
                      AND ($4::bytea IS NULL OR agent.pubkey > $4)
                      AND NOT EXISTS (
                          SELECT 1 FROM relay_members direct
                          WHERE direct.community_id = agent.community_id
                            AND direct.pubkey = encode(agent.pubkey, 'hex')
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM community_bans ban
                          WHERE ban.community_id = agent.community_id
                            AND ban.pubkey IN (agent.pubkey, agent.agent_owner_pubkey)
                            AND ban.banned
                            AND (ban.ban_expires_at IS NULL OR ban.ban_expires_at > now())
                      )
                    ORDER BY agent.pubkey
                    LIMIT $5
                ) page
            ), '[]'::jsonb)
            FROM authority
            "#,
        )
        .bind(community.as_uuid())
        .bind(actor)
        .bind(globally_members_only)
        .bind(after)
        .bind(limit)
        .bind(relay_delegation_enabled)
        .fetch_optional(&mut *conn)
        .await?;
        Ok(rows.map(|Json(items)| items))
    }
}
