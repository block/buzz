//! Signed relay-side Git repository grant and revocation commands (`kind:9062`).
//!
//! Grants live in authoritative community state rather than offline NIP-OA tags.
//! Every command explicitly binds a single `community` UUID and single `repo`
//! coordinate (no wildcard `repo=*`), and every grant requires an explicit
//! `expires_at` Unix timestamp.

use super::{hex_key, singleton, GrantAction, RepoCoordinate, MAX_DOCUMENT_BYTES};
use crate::kind::KIND_GIT_GRANT;
use nostr::{Event, EventBuilder, Kind, PublicKey, Tag};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Built-in maximum grant lifetime (7 days) enforced even when a community has
/// not yet published a `Floor` document. A community floor may tighten this cap.
pub const DEFAULT_MAX_GRANT_SECONDS: u64 = 7 * 24 * 3600;

/// Strict wire body for a `KIND_GIT_GRANT` command event.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GrantDocument {
    /// Wire schema version; currently 1.
    pub version: u32,
    /// The operation to apply.
    #[serde(flatten)]
    pub op: GrantOpBody,
}

/// Operation encoded in a signed grant command.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum GrantOpBody {
    /// Grant an agent time-bounded access to one repository.
    Grant {
        /// Lowercase hex public key of the agent receiving the grant.
        agent: String,
        /// Highest Git action granted (`read`, `push`, or `manage`).
        level: GrantAction,
        /// Mandatory Unix timestamp (seconds) when the grant expires.
        expires_at: u64,
    },
    /// Revoke one grant by ID or all active grants for an agent on this repo.
    Revoke {
        /// Specific grant row UUID to revoke, if targeting a single grant.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_id: Option<Uuid>,
        /// Lowercase hex public key of the agent whose grants to revoke.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
    },
}

/// Parsed, validated operation carried by a [`GrantCommand`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantOp {
    /// Create a time-bounded grant on one repository.
    Grant {
        /// Target agent public key.
        agent: PublicKey,
        /// Highest action granted.
        level: GrantAction,
        /// Mandatory Unix expiry timestamp (seconds).
        expires_at: u64,
    },
    /// Revoke active grant(s) on one repository.
    Revoke {
        /// Specific grant UUID, if provided.
        grant_id: Option<Uuid>,
        /// Specific agent public key, if provided.
        agent: Option<PublicKey>,
    },
}

/// Verified, community- and repo-scoped grant or revocation command.
#[derive(Clone, Debug)]
pub struct GrantCommand {
    /// Community explicitly bound by the signature.
    pub community: Uuid,
    /// Single repository coordinate this command applies to.
    pub repo: RepoCoordinate,
    /// Parsed operation.
    pub op: GrantOp,
}

impl GrantCommand {
    /// Verify and parse a signed `KIND_GIT_GRANT` command.
    pub fn parse(event: &Event) -> Result<Self, String> {
        if event.kind.as_u16() as u32 != KIND_GIT_GRANT {
            return Err("wrong grant command kind".into());
        }
        event
            .verify()
            .map_err(|_| "invalid grant command signature")?;
        if event.content.len() > MAX_DOCUMENT_BYTES {
            return Err("grant command too large".into());
        }
        let community = singleton(event, "community")?
            .parse()
            .map_err(|_| "invalid community UUID")?;
        let repo: RepoCoordinate = singleton(event, "repo")?.parse()?;
        for tag in event.tags.iter() {
            let fields = tag.as_slice();
            let name = fields.first().map(String::as_str).unwrap_or_default();
            if !matches!(name, "community" | "repo" | "auth") {
                return Err(format!("unsupported grant command tag: {name}"));
            }
        }
        let doc: GrantDocument = serde_json::from_str(&event.content).map_err(|e| e.to_string())?;
        if doc.version != 1 {
            return Err("unsupported grant command version".into());
        }
        let op = match doc.op {
            GrantOpBody::Grant {
                agent,
                level,
                expires_at,
            } => {
                if !hex_key(&agent) {
                    return Err("agent must be a 64-char lowercase hex pubkey".into());
                }
                let agent =
                    PublicKey::from_hex(&agent).map_err(|_| "invalid agent pubkey".to_string())?;
                if agent == event.pubkey {
                    return Err("cannot grant repository access to yourself".into());
                }
                if expires_at == 0 || expires_at > u32::MAX as u64 {
                    return Err("expires_at out of valid Unix timestamp range".into());
                }
                GrantOp::Grant {
                    agent,
                    level,
                    expires_at,
                }
            }
            GrantOpBody::Revoke { grant_id, agent } => {
                let agent = match agent {
                    Some(hex) => {
                        if !hex_key(&hex) {
                            return Err("agent must be a 64-char lowercase hex pubkey".into());
                        }
                        Some(
                            PublicKey::from_hex(&hex)
                                .map_err(|_| "invalid agent pubkey".to_string())?,
                        )
                    }
                    None => None,
                };
                if grant_id.is_none() && agent.is_none() {
                    return Err("revoke requires grant_id and/or agent".into());
                }
                GrantOp::Revoke { grant_id, agent }
            }
        };
        Ok(Self {
            community,
            repo,
            op,
        })
    }
}

/// Build an unsigned `KIND_GIT_GRANT` event granting `agent` access to `repo`.
pub fn grant_command_builder(
    community: Uuid,
    repo: &RepoCoordinate,
    agent: &PublicKey,
    level: GrantAction,
    expires_at: u64,
) -> Result<EventBuilder, String> {
    if expires_at == 0 || expires_at > u32::MAX as u64 {
        return Err("expires_at out of valid Unix timestamp range".into());
    }
    let content = serde_json::to_string(&GrantDocument {
        version: 1,
        op: GrantOpBody::Grant {
            agent: agent.to_hex(),
            level,
            expires_at,
        },
    })
    .map_err(|e| e.to_string())?;
    build_event(community, repo, content)
}

/// Build an unsigned `KIND_GIT_GRANT` event revoking grant(s) on `repo`.
pub fn revoke_command_builder(
    community: Uuid,
    repo: &RepoCoordinate,
    grant_id: Option<Uuid>,
    agent: Option<&PublicKey>,
) -> Result<EventBuilder, String> {
    if grant_id.is_none() && agent.is_none() {
        return Err("revoke requires grant_id and/or agent".into());
    }
    let content = serde_json::to_string(&GrantDocument {
        version: 1,
        op: GrantOpBody::Revoke {
            grant_id,
            agent: agent.map(PublicKey::to_hex),
        },
    })
    .map_err(|e| e.to_string())?;
    build_event(community, repo, content)
}

fn build_event(
    community: Uuid,
    repo: &RepoCoordinate,
    content: String,
) -> Result<EventBuilder, String> {
    let tags = [
        ("community", community.to_string()),
        ("repo", repo.to_string()),
    ]
    .into_iter()
    .map(|(name, value)| Tag::parse([name.to_string(), value]).map_err(|e| e.to_string()))
    .collect::<Result<Vec<_>, _>>()?;
    Ok(EventBuilder::new(Kind::Custom(KIND_GIT_GRANT as u16), content).tags(tags))
}
