//! Ingest for NIP-OA kind:30181 agent role grants.
//!
//! This module checks the tags. The store checks active grants and applies
//! retirements at the signer's address in the grant transaction.

use std::sync::Arc;

use buzz_core::kind::KIND_NIP29_GROUP_METADATA;
use buzz_core::{StoredEvent, TenantContext};
use buzz_db::agent_grant::{GrantRefusal, GrantRole, GrantWrite, RoleGrant};
use buzz_db::Scope;
use nostr::{Event, PublicKey};
use uuid::Uuid;

use super::ingest::{DeferredNipFi, IngestError};
use crate::state::AppState;

/// A kind:30181 whose tags are well formed.
#[derive(Debug, Eq, PartialEq)]
struct GrantTags {
    agent: [u8; 32],
    role: GrantRole,
    group: Uuid,
    retires: Option<[u8; 32]>,
}

impl GrantTags {
    fn grant(&self) -> RoleGrant<'_> {
        RoleGrant {
            agent_pubkey: &self.agent,
            role: self.role,
            group_channel_id: self.group,
            retires: self.retires.as_ref().map(<[u8; 32]>::as_slice),
            nip_fi: None,
        }
    }
}

/// Whether a grant requests retirement. Full tag validation still runs at ingest.
pub(super) fn is_retirement(event: &Event) -> bool {
    matches!(optional(event, "state"), Ok(Some("retired")))
}

/// Store a kind:30181 or refuse it. The acceptance switch limits new active
/// grants. Retirements and exact resends still reach the store.
pub(super) async fn persist(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    nip_fi: Option<&DeferredNipFi>,
) -> Result<(StoredEvent, bool), IngestError> {
    let tags = parse(event, &state.relay_keypair.public_key())?;
    let scope = Scope::Home(tenant.community());
    let write = if tags.retires.is_none() && !state.config.agent_bindings {
        state.db.resent_agent_role_grant(scope, event).await
    } else {
        let nip_fi = nip_fi
            .filter(|_| tags.retires.is_none())
            .map(|fi| fi.admission_context(None))
            .transpose()?;
        state
            .db
            .store_agent_role_grant(
                scope,
                event,
                RoleGrant {
                    nip_fi,
                    ..tags.grant()
                },
            )
            .await
            .map(Some)
    }
    .map_err(|e| IngestError::Internal(format!("error: {}", e.kind())))?;
    match write {
        Some(GrantWrite::Stored(stored)) => Ok((*stored, true)),
        Some(GrantWrite::Duplicate(stored)) => Ok((*stored, false)),
        Some(GrantWrite::Refused(GrantRefusal::Disconnected)) => Err(IngestError::NipFiDenied(
            "restricted: authorization denied".into(),
        )),
        Some(GrantWrite::Refused(refusal)) => Err(rejected(refusal.reason())),
        None => Err(rejected("new agent role grants are disabled on this relay")),
    }
}

fn rejected(reason: &str) -> IngestError {
    IngestError::Rejected(format!("invalid: kind 30181: {reason}"))
}

/// Check the grant's tags against this relay. Each known tag appears once;
/// other tags are ignored.
fn parse(event: &Event, relay: &PublicKey) -> Result<GrantTags, IngestError> {
    if !event.content.is_empty() {
        return Err(rejected("content must be empty"));
    }
    let agent = hex_32(required(event, "p")?)
        .ok_or_else(|| rejected("p must be a lowercase hex pubkey"))?;
    let role = GrantRole::parse(required(event, "role")?)
        .ok_or_else(|| rejected("role must be admin or use"))?;
    let group = group_on_relay(required(event, "a")?, relay)
        .ok_or_else(|| rejected("a must name a group on this relay"))?;
    let retires = match (required(event, "state")?, optional(event, "e")?) {
        ("active", None) => None,
        ("retired", Some(id)) => {
            Some(hex_32(id).ok_or_else(|| rejected("e must be a lowercase hex event id"))?)
        }
        ("active", Some(_)) => return Err(rejected("an active grant takes no e tag")),
        ("retired", None) => return Err(rejected("a retired grant needs an e tag")),
        _ => return Err(rejected("state must be active or retired")),
    };
    let tags = GrantTags {
        agent,
        role,
        group,
        retires,
    };
    if required(event, "d")? != tags.grant().address() {
        return Err(rejected("d must be <p>:<role>:<group id from a>"));
    }
    Ok(tags)
}

fn required<'a>(event: &'a Event, name: &str) -> Result<&'a str, IngestError> {
    optional(event, name)?.ok_or_else(|| rejected(&format!("needs one {name} tag")))
}

/// The value of the event's only `name` tag; an error when it repeats.
fn optional<'a>(event: &'a Event, name: &str) -> Result<Option<&'a str>, IngestError> {
    let mut values = event
        .tags
        .iter()
        .map(nostr::Tag::as_slice)
        .filter(|tag| tag.first().is_some_and(|key| key == name))
        .map(|tag| tag.get(1).map_or("", String::as_str));
    let first = values.next();
    if values.next().is_some() {
        return Err(rejected(&format!("has more than one {name} tag")));
    }
    Ok(first)
}

/// 32 bytes written as 64 lowercase hex characters, the form `d` and tag
/// filters compare against.
fn hex_32(value: &str) -> Option<[u8; 32]> {
    if value.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return None;
    }
    hex::decode(value).ok()?.try_into().ok()
}

/// The group id an `a` tag names, if it is `39000:<this relay>:<group id>`.
fn group_on_relay(address: &str, relay: &PublicKey) -> Option<Uuid> {
    let (_, id) = address.rsplit_once(':')?;
    let group = Uuid::parse_str(id).ok()?;
    let expected = format!("{KIND_NIP29_GROUP_METADATA}:{}:{group}", relay.to_hex());
    (address == expected).then_some(group)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn grant_event(tags: &[&[&str]]) -> Event {
        let tags = tags
            .iter()
            .map(|tag| Tag::parse(tag.to_vec()).expect("tag"));
        EventBuilder::new(Kind::Custom(30181), "")
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .expect("sign grant")
    }

    struct Fixture {
        relay: PublicKey,
        agent: String,
        group: Uuid,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                relay: Keys::generate().public_key(),
                agent: Keys::generate().public_key().to_hex(),
                group: Uuid::new_v4(),
            }
        }

        fn d(&self, role: &str) -> String {
            format!("{}:{role}:{}", self.agent, self.group)
        }

        fn a(&self) -> String {
            format!("39000:{}:{}", self.relay.to_hex(), self.group)
        }

        fn reason(&self, tags: &[&[&str]]) -> String {
            match parse(&grant_event(tags), &self.relay) {
                Err(IngestError::Rejected(reason)) => reason,
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_well_formed_grant_parses_and_unknown_tags_are_ignored() {
        let f = Fixture::new();
        let (d, a) = (f.d("admin"), f.a());
        let active = [
            &["d", d.as_str()][..],
            &["p", &f.agent],
            &["role", "admin"],
            &["a", &a],
            &["state", "active"],
            &["client", "example"],
        ];
        let parsed = parse(&grant_event(&active), &f.relay).expect("active grant");
        assert_eq!(parsed.grant().address(), d);
        assert_eq!(parsed.retires, None);

        let head = "ab".repeat(32);
        let retired = [
            &["d", d.as_str()][..],
            &["p", &f.agent],
            &["role", "admin"],
            &["a", &a],
            &["state", "retired"],
            &["e", &head],
        ];
        let parsed = parse(&grant_event(&retired), &f.relay).expect("retired grant");
        assert_eq!(parsed.retires, Some([0xab; 32]));
    }

    #[test]
    fn malformed_grants_are_refused_with_the_reason() {
        let f = Fixture::new();
        let (d, a) = (f.d("use"), f.a());
        let other_relay = format!(
            "39000:{}:{}",
            Keys::generate().public_key().to_hex(),
            f.group
        );
        let base = |state: &'static str| -> Vec<Vec<String>> {
            [
                ["d", d.as_str()],
                ["p", f.agent.as_str()],
                ["role", "use"],
                ["a", a.as_str()],
                ["state", state],
            ]
            .iter()
            .map(|tag| tag.iter().map(|part| part.to_string()).collect())
            .collect()
        };
        let cases: Vec<(Vec<Vec<String>>, &str)> = vec![
            (
                with(base("active"), "a", &other_relay),
                "a must name a group on this relay",
            ),
            (
                with(base("active"), "d", &f.d("admin")),
                "d must be <p>:<role>:<group id from a>",
            ),
            (
                with(base("active"), "role", "owner"),
                "role must be admin or use",
            ),
            (
                with(base("active"), "state", "paused"),
                "state must be active or retired",
            ),
            (base("retired"), "a retired grant needs an e tag"),
            (
                added(base("active"), &["e", &"ab".repeat(32)]),
                "an active grant takes no e tag",
            ),
            (
                added(base("active"), &["p", &f.agent]),
                "has more than one p tag",
            ),
            (
                with(base("active"), "p", &f.agent.to_uppercase()),
                "p must be a lowercase hex pubkey",
            ),
            (
                added(base("retired"), &["e", &"AB".repeat(32)]),
                "e must be a lowercase hex event id",
            ),
        ];
        for (tags, reason) in cases {
            let tags: Vec<Vec<&str>> = tags
                .iter()
                .map(|tag| tag.iter().map(String::as_str).collect())
                .collect();
            let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
            assert_eq!(f.reason(&tags), format!("invalid: kind 30181: {reason}"));
        }
    }

    fn with(mut tags: Vec<Vec<String>>, name: &str, value: &str) -> Vec<Vec<String>> {
        let tag = tags.iter_mut().find(|tag| tag[0] == name).expect("tag");
        tag[1] = value.to_owned();
        tags
    }

    fn added(mut tags: Vec<Vec<String>>, tag: &[&str]) -> Vec<Vec<String>> {
        tags.push(tag.iter().map(|part| part.to_string()).collect());
        tags
    }
}
