//! Signed Git grant and revocation commands (`kind:9062`).
//!
//! A grant lives in the community, not in a tag the agent carries: the relay
//! stores it, so revoking it bites on the next request. Each command binds
//! one community and one scope, a repository or `*` for every repository in
//! that community. The level is a ceiling; at use it never exceeds the
//! owner's current role in the repository.

use super::{
    document::UniqueJson, hex_key, singleton, GrantAction, RepoCoordinate, MAX_DOCUMENT_BYTES,
};
use crate::kind::KIND_GIT_GRANT;
use nostr::{Event, EventBuilder, Kind, PublicKey, Tag};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use uuid::Uuid;

/// What a grant covers: one repository, or every repository in the community.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantScope {
    /// One repository.
    Repo(RepoCoordinate),
    /// Every repository in the signed community (`*`).
    Community,
}

impl GrantScope {
    /// The repository, unless the scope is the whole community.
    pub fn repo(&self) -> Option<&RepoCoordinate> {
        match self {
            Self::Repo(r) => Some(r),
            Self::Community => None,
        }
    }
}

impl FromStr for GrantScope {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "*" => Ok(Self::Community),
            value => value.parse().map(Self::Repo),
        }
    }
}

impl std::fmt::Display for GrantScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Repo(r) => r.fmt(f),
            Self::Community => f.write_str("*"),
        }
    }
}

/// Wire body of a grant command; the flattened operation refuses unknown
/// fields (serde cannot also deny them here).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct GrantDocument {
    version: u32,
    #[serde(flatten)]
    op: GrantOpBody,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum GrantOpBody {
    Grant {
        agent: String,
        level: GrantAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<u64>,
    },
    Revoke {
        grant: String,
    },
}

/// A parsed grant operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantOp {
    /// Grant `agent` up to `level`, until `expires_at` (Unix seconds) if set.
    Grant {
        /// The agent, whose recorded owner must be the signer.
        agent: PublicKey,
        /// The highest action granted.
        level: GrantAction,
        /// When it lapses; `None` is unbounded, refused under a lifetime cap.
        expires_at: Option<u64>,
    },
    /// Revoke the grant this command event created.
    Revoke {
        /// The granting command's event ID, lowercase hexadecimal.
        grant: String,
    },
}

/// A verified grant command, bound to one community and one scope.
#[derive(Clone, Debug)]
pub struct GrantCommand {
    /// Community explicitly bound by the signature.
    pub community: Uuid,
    /// The repository, or the whole community.
    pub scope: GrantScope,
    /// The operation.
    pub op: GrantOp,
}

impl GrantCommand {
    /// Verify and parse a signed grant command, without assuming authority
    /// or freshness.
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
        let scope = singleton(event, "repo")?.parse()?;
        for tag in event.tags.iter() {
            let name = tag.as_slice().first().map(String::as_str);
            if !matches!(name, Some("community" | "repo" | "auth")) {
                return Err(format!(
                    "unsupported grant command tag: {}",
                    name.unwrap_or_default()
                ));
            }
        }
        serde_json::from_str::<UniqueJson>(&event.content).map_err(|e| e.to_string())?;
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
                let agent = key(&agent)?;
                if agent == event.pubkey {
                    return Err("cannot grant to yourself".into());
                }
                expiry(expires_at)?;
                GrantOp::Grant {
                    agent,
                    level,
                    expires_at,
                }
            }
            GrantOpBody::Revoke { grant } => {
                if !hex_key(&grant) {
                    return Err("grant must be a lowercase event ID".into());
                }
                GrantOp::Revoke { grant }
            }
        };
        Ok(Self {
            community,
            scope,
            op,
        })
    }
}

fn key(hex: &str) -> Result<PublicKey, String> {
    hex_key(hex)
        .then(|| PublicKey::from_hex(hex).ok())
        .flatten()
        .ok_or_else(|| "agent must be a lowercase hexadecimal public key".into())
}

fn expiry(expires_at: Option<u64>) -> Result<(), String> {
    match expires_at {
        Some(0) => Err("expires_at must be a Unix time".into()),
        Some(at) if at > u32::MAX as u64 => Err("expires_at must be a Unix time".into()),
        _ => Ok(()),
    }
}

/// Build an unsigned command granting `agent` up to `level` in `scope`.
pub fn grant_command_builder(
    community: Uuid,
    scope: &GrantScope,
    agent: &PublicKey,
    level: GrantAction,
    expires_at: Option<u64>,
) -> Result<EventBuilder, String> {
    expiry(expires_at)?;
    build(
        community,
        scope,
        GrantOpBody::Grant {
            agent: agent.to_hex(),
            level,
            expires_at,
        },
    )
}

/// Build an unsigned command revoking the grant event `grant` in `scope`.
pub fn revoke_command_builder(
    community: Uuid,
    scope: &GrantScope,
    grant: &str,
) -> Result<EventBuilder, String> {
    if !hex_key(grant) {
        return Err("grant must be a lowercase event ID".into());
    }
    build(
        community,
        scope,
        GrantOpBody::Revoke {
            grant: grant.into(),
        },
    )
}

fn build(community: Uuid, scope: &GrantScope, op: GrantOpBody) -> Result<EventBuilder, String> {
    let content =
        serde_json::to_string(&GrantDocument { version: 1, op }).map_err(|e| e.to_string())?;
    let tags = [
        ("community", community.to_string()),
        ("repo", scope.to_string()),
    ]
    .into_iter()
    .map(|(name, value)| Tag::parse([name.to_string(), value]).map_err(|e| e.to_string()))
    .collect::<Result<Vec<_>, _>>()?;
    Ok(EventBuilder::new(Kind::Custom(KIND_GIT_GRANT as u16), content).tags(tags))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    fn signed(keys: &Keys, builder: EventBuilder) -> Event {
        builder.sign_with_keys(keys).unwrap()
    }

    #[test]
    fn a_grant_round_trips_for_a_repo_or_the_community() {
        let (owner, agent) = (Keys::generate(), Keys::generate().public_key());
        let community = Uuid::new_v4();
        let repo = GrantScope::Repo(format!("30617:{}:x", "a".repeat(64)).parse().unwrap());
        for (scope, expires_at) in [(repo, Some(1_000)), (GrantScope::Community, None)] {
            let builder =
                grant_command_builder(community, &scope, &agent, GrantAction::Push, expires_at)
                    .unwrap();
            let command = GrantCommand::parse(&signed(&owner, builder)).unwrap();
            assert_eq!(command.community, community);
            assert_eq!(command.scope, scope);
            assert_eq!(
                command.op,
                GrantOp::Grant {
                    agent,
                    level: GrantAction::Push,
                    expires_at
                }
            );
        }
    }

    #[test]
    fn grant_commands_use_the_governance_duplicate_key_guard() {
        let owner = Keys::generate();
        let community = Uuid::new_v4().to_string();
        let agent = Keys::generate().public_key().to_hex();
        let tags = [
            Tag::parse(["community", &community]).unwrap(),
            Tag::parse(["repo", "*"]).unwrap(),
        ];
        let content = format!(
            r#"{{"version":1,"op":"grant","agent":"{agent}","level":"read","level":"push"}}"#
        );
        let event = signed(
            &owner,
            EventBuilder::new(Kind::Custom(KIND_GIT_GRANT as u16), content).tags(tags),
        );
        let error = GrantCommand::parse(&event).unwrap_err();
        assert!(error.contains("duplicate JSON object key"), "{error}");
    }

    #[test]
    fn a_command_refuses_what_it_does_not_name_exactly() {
        let owner = Keys::generate();
        let community = Uuid::new_v4();
        let raw = |tags: Vec<[&str; 2]>, content: &str| {
            let tags = tags.into_iter().map(|t| Tag::parse(t).unwrap());
            signed(
                &owner,
                EventBuilder::new(Kind::Custom(KIND_GIT_GRANT as u16), content).tags(tags),
            )
        };
        let c = community.to_string();
        let agent = Keys::generate().public_key().to_hex();
        let grant = format!(r#"{{"version":1,"op":"grant","agent":"{agent}","level":"push"}}"#);
        assert!(GrantCommand::parse(&raw(vec![["community", &c], ["repo", "*"]], &grant)).is_ok());
        for (tags, content) in [
            (vec![["community", &c]], grant.clone()),
            (vec![["community", &c], ["repo", "**"]], grant.clone()),
            (
                vec![["community", &c], ["repo", "*"], ["p", &agent]],
                grant.clone(),
            ),
            (
                vec![["community", &c], ["repo", "*"]],
                grant.replace("push", "own"),
            ),
            (
                vec![["community", &c], ["repo", "*"]],
                grant.replace("}", r#","x":1}"#),
            ),
            (
                vec![["community", &c], ["repo", "*"]],
                grant.replace("}", r#","expires_at":0}"#),
            ),
            (
                vec![["community", &c], ["repo", "*"]],
                grant.replace(&agent, &agent.to_uppercase()),
            ),
            (
                vec![["community", &c], ["repo", "*"]],
                grant.replace(&agent, &owner.public_key().to_hex()),
            ),
            (
                vec![["community", &c], ["repo", "*"]],
                r#"{"version":1,"op":"revoke","grant":"x"}"#.into(),
            ),
            (
                vec![["community", &c], ["repo", "*"]],
                grant.replace(r#""version":1"#, r#""version":2"#),
            ),
        ] {
            assert!(
                GrantCommand::parse(&raw(tags, &content)).is_err(),
                "{content}"
            );
        }
        let id = "b".repeat(64);
        let revoke = revoke_command_builder(community, &GrantScope::Community, &id).unwrap();
        assert_eq!(
            GrantCommand::parse(&signed(&owner, revoke)).unwrap().op,
            GrantOp::Revoke { grant: id }
        );
    }
}
