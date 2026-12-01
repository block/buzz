//! Community moderation authorization (Phase 1 contract).
//!
//! One capability seam for every moderation decision, per
//! `PLANS/COMMUNITY_MODERATION_PLAN.md` §0.1: roles are community
//! `owner`/`admin` (from tenant-scoped `relay_members`), the community
//! moderator grant, and existing channel-level owner/admin. All authorization
//! routes through [`authorize_moderation_action`].
//!
//! ## Tenant invariant
//! Authority never crosses the tenant fence: the actor's role is read from
//! `relay_members` / `channel_members` under `tenant.community()` only, and
//! callers must have already resolved `target` inside the same tenant.
//!
//! Lane ownership: L2 (Mari). Signatures below are the contract.

use buzz_db::Scope;
use std::sync::Arc;

use buzz_core::community::{CommunityAuthority, CommunityGrant};
use buzz_core::tenant::TenantContext;
use uuid::Uuid;

use crate::state::AppState;

/// A moderation capability being exercised.
///
/// Capability grid: community owner/admin hold all of these community-wide;
/// community moderators hold `DeleteMessage`/`Timeout`/`Untimeout`
/// community-wide; channel owner/admin hold `DeleteMessage`/`Kick` within
/// their channel only; members hold none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModerationAction {
    /// Delete any message (kind:9005 path).
    DeleteMessage,
    /// Remove/kick a user from a channel (kind:9001 path).
    Kick,
    /// Ban a user from the community (community owner/admin only).
    Ban,
    /// Lift a community ban.
    Unban,
    /// Time-box a user's writes (community owner/admin only).
    Timeout,
    /// Clear a timeout early.
    Untimeout,
    /// Resolve/dismiss/escalate reports in the moderation queue.
    ResolveReport,
    /// Read the moderation queue and audit log.
    ViewQueue,
}

/// What the action is aimed at (already tenant-resolved by the caller).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModerationTarget<'a> {
    /// An event (32-byte id) in `channel_id`'s community.
    Event(&'a [u8]),
    /// A member pubkey in this community.
    Pubkey(&'a [u8]),
    /// No specific target (queue/audit reads).
    None,
}

/// Why an authorization succeeded — recorded in the audit row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModerationAuthority {
    /// Actor is community `owner` in `relay_members`.
    CommunityOwner,
    /// Actor is community `admin` in `relay_members`.
    CommunityAdmin,
    /// Actor holds the community moderator grant.
    CommunityModerator,
    /// Actor is channel owner/admin of the target's channel.
    ChannelRole,
}

/// A refused moderation action, distinct from a failed lookup. Its message is
/// client-safe.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ModerationDenied(&'static str);

/// Whether a moderator is barred from acting on `target`: an owner, admin or
/// fellow moderator.
fn outranks_moderator(target: &CommunityAuthority) -> bool {
    target.is_steward() || target.has_grant(CommunityGrant::Moderator)
}

/// The capabilities a community moderator holds community-wide.
fn moderator_may(action: ModerationAction) -> bool {
    matches!(
        action,
        ModerationAction::DeleteMessage | ModerationAction::Timeout | ModerationAction::Untimeout
    )
}

/// Decide whether `actor` may perform `action` on `target`.
///
/// - Community `owner`/`admin` (tenant-scoped `relay_members.role`) are
///   authorized for every [`ModerationAction`] in any channel of their
///   community.
/// - A community moderator may delete messages and time members out or lift
///   their timeouts, community-wide, but never against an owner, admin or
///   fellow moderator, and a timeout target must be a member of this
///   community.
/// - Channel owner/admin keep their existing channel-local authority for
///   `DeleteMessage`/`Kick` (via `channel_id`).
/// - Guard rails: an admin cannot ban/timeout the community owner or a fellow
///   admin; only the owner can action an admin.
///
/// For `DeleteMessage`, `target` is the message author's pubkey.
///
/// Returns the matched authority for the audit row. A refusal is a
/// [`ModerationDenied`] error; any other error is a failed lookup.
pub async fn authorize_moderation_action(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    actor_pubkey: &[u8],
    channel_id: Option<Uuid>,
    target: ModerationTarget<'_>,
    action: ModerationAction,
) -> anyhow::Result<ModerationAuthority> {
    let community = tenant.community();
    let actor =
        super::side_effects::community_authority(state, community, &hex::encode(actor_pubkey))
            .await?;

    // The target's standing is read only when a guard rail depends on it, so
    // the owner and channel-role paths stay at a single query.
    let reads_target = match actor.role() {
        Some("owner") => false,
        Some("admin") => matches!(action, ModerationAction::Ban | ModerationAction::Timeout),
        _ => actor.has_grant(CommunityGrant::Moderator) && moderator_may(action),
    };
    let target_standing = match target {
        ModerationTarget::Pubkey(pk) if reads_target => Some(
            super::side_effects::community_authority(state, community, &hex::encode(pk)).await?,
        ),
        _ => None,
    };

    let channel_role = match (actor.role(), action, channel_id) {
        (Some("owner") | Some("admin"), _, _) => None,
        (_, ModerationAction::DeleteMessage | ModerationAction::Kick, Some(channel_id)) => {
            state
                .db
                .get_member_role(Scope::Channel(community, channel_id), actor_pubkey)
                .await?
        }
        _ => None,
    };

    decide_authority(
        &actor,
        target_standing.as_ref(),
        channel_role.as_deref(),
        action,
    )
}

/// The kinds community-wide authority (owner, admin, moderator) may remove
/// from a channel: messages, never structural channel state such as its
/// relay-signed metadata. Channel owners and admins keep their channel-local
/// scope.
pub(crate) const COMMUNITY_REMOVABLE_KINDS: [u32; 5] = [
    buzz_core::kind::KIND_STREAM_MESSAGE,
    buzz_core::kind::KIND_STREAM_MESSAGE_V2,
    buzz_core::kind::KIND_STREAM_MESSAGE_DIFF,
    buzz_core::kind::KIND_FORUM_POST,
    buzz_core::kind::KIND_FORUM_COMMENT,
];

/// The decision [`authorize_moderation_action`] made, for the write to repeat
/// with the actor's and target's community standing read under its locks, so
/// a revoked grant or a promoted target cannot commit on a stale read.
/// `channel_role` is the actor's channel role as the caller resolved it.
pub(crate) fn standing_rule(
    action: ModerationAction,
    channel_role: Option<String>,
) -> impl Fn(&CommunityAuthority, &CommunityAuthority) -> bool + Send + Sync {
    move |actor, target| {
        decide_authority(actor, Some(target), channel_role.as_deref(), action).is_ok()
    }
}

/// Pure authorization decision from resolved authorities — the policy,
/// factored out of the I/O so it is exhaustively unit-testable.
///
/// - `target`: the target's community authority, when a guard rail needs it.
///   A target with no `relay_members` row has no role.
/// - `channel_role`: the actor's channel role, resolved by the caller only when
///   community authority does not apply and the action is channel-local.
fn decide_authority(
    actor: &CommunityAuthority,
    target: Option<&CommunityAuthority>,
    channel_role: Option<&str>,
    action: ModerationAction,
) -> anyhow::Result<ModerationAuthority> {
    match actor.role() {
        // Owner holds every capability, community-wide, with no guard rail.
        Some("owner") => return Ok(ModerationAuthority::CommunityOwner),
        // Admin holds every capability, but cannot ban/timeout the owner or a
        // fellow admin — only the owner may action an admin. The guard trips only
        // on a target *role* of owner/admin: a target with no `relay_members` row
        // (a drive-by spammer who already left) is bannable. Unban/Untimeout lift
        // a restriction and are intentionally unguarded at this role seam. The
        // command handler separately rejects a banned actor on every transport,
        // so the reachable case is an unrestricted admin lifting another admin's
        // restriction; that remains benign, audited, and owner-reversible.
        Some("admin") => {
            if matches!(action, ModerationAction::Ban | ModerationAction::Timeout)
                && matches!(
                    target.and_then(CommunityAuthority::role),
                    Some("owner") | Some("admin")
                )
            {
                return Err(ModerationDenied(
                    "an admin cannot ban or time out a community owner or fellow admin",
                )
                .into());
            }
            return Ok(ModerationAuthority::CommunityAdmin);
        }
        _ => {}
    }
    let mut denial = "moderator access required";
    if actor.has_grant(CommunityGrant::Moderator) && moderator_may(action) {
        match target {
            Some(t) if outranks_moderator(t) => {
                denial = "a moderator cannot act on a community owner, admin or moderator";
            }
            Some(t) if t.role().is_none() && action != ModerationAction::DeleteMessage => {
                denial = "the target is not a member of this community";
            }
            _ => return Ok(ModerationAuthority::CommunityModerator),
        }
    }
    // A moderator's guard rail never removes channel-local authority they
    // already hold as channel owner/admin.
    match (action, channel_role) {
        (
            ModerationAction::DeleteMessage | ModerationAction::Kick,
            Some("owner") | Some("admin"),
        ) => Ok(ModerationAuthority::ChannelRole),
        _ => Err(ModerationDenied(denial).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every community-wide action a community owner can take. Channel-local
    /// actions (DeleteMessage/Kick) are included — the owner holds them too.
    const ALL_ACTIONS: [ModerationAction; 8] = [
        ModerationAction::DeleteMessage,
        ModerationAction::Kick,
        ModerationAction::Ban,
        ModerationAction::Unban,
        ModerationAction::Timeout,
        ModerationAction::Untimeout,
        ModerationAction::ResolveReport,
        ModerationAction::ViewQueue,
    ];

    fn standing(role: Option<&str>, moderator: bool) -> CommunityAuthority {
        let grants = if moderator {
            vec!["moderator".to_string()]
        } else {
            Vec::new()
        };
        CommunityAuthority::new(role, &grants)
    }

    fn decide(
        actor: Option<&str>,
        target: Option<&str>,
        channel_role: Option<&str>,
        action: ModerationAction,
    ) -> anyhow::Result<ModerationAuthority> {
        decide_authority(
            &standing(actor, false),
            Some(&standing(target, false)),
            channel_role,
            action,
        )
    }

    fn moderator(
        target: Option<CommunityAuthority>,
        channel_role: Option<&str>,
        action: ModerationAction,
    ) -> anyhow::Result<ModerationAuthority> {
        decide_authority(
            &standing(Some("member"), true),
            target.as_ref(),
            channel_role,
            action,
        )
    }

    fn ok(r: anyhow::Result<ModerationAuthority>) -> ModerationAuthority {
        r.expect("expected authorization")
    }

    #[test]
    fn community_owner_authorized_for_everything() {
        for action in ALL_ACTIONS {
            // Even against another owner/admin target: the owner has no guard rail.
            assert_eq!(
                ok(decide(Some("owner"), Some("admin"), None, action)),
                ModerationAuthority::CommunityOwner,
                "owner must be authorized for {action:?}"
            );
        }
    }

    #[test]
    fn community_admin_authorized_against_non_privileged_targets() {
        for action in ALL_ACTIONS {
            // Target is a plain member (or unknown) — admin holds every capability.
            assert_eq!(
                ok(decide(Some("admin"), Some("member"), None, action)),
                ModerationAuthority::CommunityAdmin,
                "admin must be authorized for {action:?} against a member"
            );
            assert_eq!(
                ok(decide(Some("admin"), None, None, action)),
                ModerationAuthority::CommunityAdmin,
                "admin must be authorized for {action:?} against a non-member"
            );
        }
    }

    #[test]
    fn admin_cannot_ban_or_timeout_owner_or_fellow_admin() {
        for target in ["owner", "admin"] {
            for action in [ModerationAction::Ban, ModerationAction::Timeout] {
                assert!(
                    decide(Some("admin"), Some(target), None, action).is_err(),
                    "admin must not {action:?} a community {target}"
                );
            }
        }
    }

    #[test]
    fn admin_can_ban_or_timeout_a_non_member_target() {
        // A target with no `relay_members` row (e.g. a drive-by spammer who
        // already left) must still be bannable — the guard trips on a privileged
        // *role*, never on a missing row.
        for action in [ModerationAction::Ban, ModerationAction::Timeout] {
            assert_eq!(
                ok(decide(Some("admin"), None, None, action)),
                ModerationAuthority::CommunityAdmin,
                "admin must be able to {action:?} a non-member target"
            );
            // A plain member target is likewise fair game.
            assert_eq!(
                ok(decide(Some("admin"), Some("member"), None, action)),
                ModerationAuthority::CommunityAdmin,
                "admin must be able to {action:?} a plain member"
            );
        }
    }

    #[test]
    fn admin_guard_rail_is_scoped_to_ban_and_timeout() {
        // Reversals and non-restriction actions against an admin target are allowed —
        // the guard rail protects against *applying* a restriction, not lifting one.
        for action in [
            ModerationAction::Unban,
            ModerationAction::Untimeout,
            ModerationAction::DeleteMessage,
            ModerationAction::Kick,
            ModerationAction::ResolveReport,
            ModerationAction::ViewQueue,
        ] {
            assert_eq!(
                ok(decide(Some("admin"), Some("admin"), None, action)),
                ModerationAuthority::CommunityAdmin,
                "admin must be authorized for {action:?} even against an admin target"
            );
        }
    }

    #[test]
    fn channel_role_covers_only_delete_and_kick() {
        for role in ["owner", "admin"] {
            for action in [ModerationAction::DeleteMessage, ModerationAction::Kick] {
                assert_eq!(
                    ok(decide(None, None, Some(role), action)),
                    ModerationAuthority::ChannelRole,
                    "channel {role} must be authorized for {action:?}"
                );
            }
            // No community authority: channel role does NOT grant community actions.
            for action in [
                ModerationAction::Ban,
                ModerationAction::Timeout,
                ModerationAction::Unban,
                ModerationAction::Untimeout,
                ModerationAction::ResolveReport,
                ModerationAction::ViewQueue,
            ] {
                assert!(
                    decide(None, None, Some(role), action).is_err(),
                    "channel {role} must NOT be authorized for community action {action:?}"
                );
            }
        }
    }

    #[test]
    fn plain_channel_member_and_stranger_are_denied() {
        for action in ALL_ACTIONS {
            assert!(
                decide(None, None, Some("member"), action).is_err(),
                "channel member must be denied {action:?}"
            );
            assert!(
                decide(None, None, None, action).is_err(),
                "user with no role must be denied {action:?}"
            );
        }
    }

    #[test]
    fn moderator_holds_only_delete_and_timeouts_against_members() {
        let member = || Some(standing(Some("member"), false));
        for action in [
            ModerationAction::DeleteMessage,
            ModerationAction::Timeout,
            ModerationAction::Untimeout,
        ] {
            assert_eq!(
                ok(moderator(member(), None, action)),
                ModerationAuthority::CommunityModerator,
                "moderator must be authorized for {action:?} against a member"
            );
        }
        for action in [
            ModerationAction::Ban,
            ModerationAction::Unban,
            ModerationAction::Kick,
            ModerationAction::ResolveReport,
            ModerationAction::ViewQueue,
        ] {
            assert!(
                moderator(member(), None, action).is_err(),
                "moderator must not be authorized for {action:?}"
            );
        }
    }

    #[test]
    fn moderator_cannot_act_on_privileged_targets() {
        for target in [
            standing(Some("owner"), false),
            standing(Some("admin"), false),
            standing(Some("member"), true),
        ] {
            for action in [
                ModerationAction::DeleteMessage,
                ModerationAction::Timeout,
                ModerationAction::Untimeout,
            ] {
                assert!(
                    moderator(Some(target.clone()), None, action).is_err(),
                    "moderator must not {action:?} {target:?}"
                );
            }
        }
    }

    #[test]
    fn moderator_times_out_only_community_members() {
        let stranger = || Some(CommunityAuthority::default());
        for action in [ModerationAction::Timeout, ModerationAction::Untimeout] {
            assert!(
                moderator(stranger(), None, action).is_err(),
                "moderator must not {action:?} a non-member"
            );
        }
        assert_eq!(
            ok(moderator(stranger(), None, ModerationAction::DeleteMessage)),
            ModerationAuthority::CommunityModerator,
            "a departed member's message stays removable"
        );
    }

    #[test]
    fn moderator_who_is_channel_admin_keeps_channel_authority() {
        let owner = Some(standing(Some("owner"), false));
        assert!(moderator(owner.clone(), None, ModerationAction::DeleteMessage).is_err());
        assert_eq!(
            ok(moderator(
                owner,
                Some("admin"),
                ModerationAction::DeleteMessage
            )),
            ModerationAuthority::ChannelRole,
        );
        assert_eq!(
            ok(moderator(None, Some("admin"), ModerationAction::Kick)),
            ModerationAuthority::ChannelRole,
        );
    }
}
