//! Community-level roles and settings shared across crates.
//!
//! A community member has one role (`owner`, `admin` or `member`, stored in
//! `relay_members.role`) and any number of grants. Grants add one area of
//! authority without the rest of an admin's: owners and admins appoint them
//! with kind:9034, and the kind:13534 roster lists them as
//! `["grant", <pubkey>, <grant>]`. Grants never change channel roles.

use std::fmt;
use std::str::FromStr;

/// An area of community authority that owners and admins appoint members to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommunityGrant {
    /// Curates the community's channels.
    Maintainer,
}

impl CommunityGrant {
    /// Every grant, in roster order.
    pub const ALL: [Self; 1] = [Self::Maintainer];

    /// Canonical string representation (matches the DB value and Nostr tags).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Maintainer => "maintainer",
        }
    }
}

impl fmt::Display for CommunityGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CommunityGrant {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|grant| grant.as_str() == s)
            .ok_or_else(|| format!("unknown community grant: {s}"))
    }
}

/// Who may create shared channels in a community.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelCreationPolicy {
    /// Every member. The default, and the behavior before the setting existed.
    #[default]
    Members,
    /// Only owners, admins and maintainers.
    Maintainers,
}

impl ChannelCreationPolicy {
    /// Canonical string representation (matches the DB column, the kind:9037
    /// tag and NIP-11).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Members => "members",
            Self::Maintainers => "maintainers",
        }
    }

    /// Parse a stored value for an authorization decision. An unknown value
    /// is treated as [`ChannelCreationPolicy::Maintainers`], so it can never
    /// widen who may create.
    pub fn parse_fail_closed(value: &str) -> Self {
        value.parse().unwrap_or(Self::Maintainers)
    }
}

impl FromStr for ChannelCreationPolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "members" => Ok(Self::Members),
            "maintainers" => Ok(Self::Maintainers),
            other => Err(format!("unknown channel creation policy: {other}")),
        }
    }
}

/// A community member's authority: their role and grants.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommunityAuthority {
    role: Option<String>,
    grants: Vec<CommunityGrant>,
}

impl CommunityAuthority {
    /// The authority of a roster row. `role` is `None` for a pubkey with no
    /// row; unknown grant names are dropped.
    pub fn new(role: Option<&str>, grants: &[String]) -> Self {
        Self {
            role: role.map(str::to_owned),
            grants: grants.iter().filter_map(|g| g.parse().ok()).collect(),
        }
    }

    /// Whether the member is the community's owner or an admin.
    pub fn is_steward(&self) -> bool {
        matches!(self.role.as_deref(), Some("owner" | "admin"))
    }

    /// Whether the member holds `grant`.
    pub fn has_grant(&self, grant: CommunityGrant) -> bool {
        self.grants.contains(&grant)
    }

    /// Whether the member may maintain channels: an owner, an admin or a
    /// maintainer.
    pub fn may_maintain_channels(&self) -> bool {
        self.is_steward() || self.has_grant(CommunityGrant::Maintainer)
    }

    /// Whether the member may create a shared channel under `policy`.
    pub fn may_create_shared_channel(&self, policy: ChannelCreationPolicy) -> bool {
        match policy {
            ChannelCreationPolicy::Members => true,
            ChannelCreationPolicy::Maintainers => self.may_maintain_channels(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_round_trip() {
        for grant in CommunityGrant::ALL {
            assert_eq!(grant.as_str().parse::<CommunityGrant>(), Ok(grant));
        }
        assert!("admin".parse::<CommunityGrant>().is_err());
    }

    #[test]
    fn unknown_policy_fails_closed() {
        assert_eq!(
            ChannelCreationPolicy::parse_fail_closed("members"),
            ChannelCreationPolicy::Members
        );
        assert_eq!(
            ChannelCreationPolicy::parse_fail_closed("everyone"),
            ChannelCreationPolicy::Maintainers
        );
    }

    #[test]
    fn creation_authority_by_role_and_grant() {
        let restricted = ChannelCreationPolicy::Maintainers;
        let grants = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let member = CommunityAuthority::new(Some("member"), &[]);
        let moderator = CommunityAuthority::new(Some("member"), &grants(&["moderator"]));
        let maintainer = CommunityAuthority::new(Some("member"), &grants(&["maintainer"]));
        let stranger = CommunityAuthority::new(None, &[]);
        for steward in ["owner", "admin"] {
            assert!(
                CommunityAuthority::new(Some(steward), &[]).may_create_shared_channel(restricted)
            );
        }
        assert!(maintainer.may_create_shared_channel(restricted));
        assert!(!member.may_create_shared_channel(restricted));
        assert!(!moderator.may_create_shared_channel(restricted));
        assert!(!stranger.may_create_shared_channel(restricted));
        assert!(member.may_create_shared_channel(ChannelCreationPolicy::Members));
        assert!(!maintainer.is_steward());
    }

    #[test]
    fn maintainers_are_stewards_or_hold_the_grant() {
        let grants = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        for steward in ["owner", "admin"] {
            assert!(CommunityAuthority::new(Some(steward), &[]).may_maintain_channels());
        }
        let maintainer = CommunityAuthority::new(Some("member"), &grants(&["maintainer"]));
        assert!(maintainer.may_maintain_channels());
        assert!(!maintainer.is_steward());
        assert!(!CommunityAuthority::new(Some("member"), &[]).may_maintain_channels());
        assert!(!CommunityAuthority::new(None, &grants(&["maintainer"])).is_steward());
    }
}
