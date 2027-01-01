//! Pure NIP-29 channel membership-authority decisions (kinds 9000/9001/9022).
//!
//! `validate_admin_event` in [`super::side_effects`] keeps every database read;
//! this module holds only the policy those reads feed. Each function takes
//! already-resolved data and returns a typed decision, so the authorization
//! rules are exhaustively unit-testable without Postgres or Redis — the same
//! shell/pure split [`super::moderation_authz`] uses for the moderation
//! capability grid.
//!
//! ## Error strings are the wire contract
//!
//! Every [`ChannelAuthzError`] message is returned to clients verbatim in the
//! NIP-29 `OK` frame. The variants deliberately preserve the two historically
//! distinct last-owner phrasings — [`ChannelAuthzError::LastOwnerRemoval`] for
//! the pre-storage validator and
//! [`ChannelAuthzError::LastOwnerRemovalTransferFirst`] for the side-effect
//! appliers. The *rule* is defined once in [`is_sole_owner`]; only the wording
//! differs per call site.

use buzz_db::channel::{
    decide_member_put, ChannelJoinRole, MemberPut, MemberPutDenial, MemberRecord, MemberRole,
};

/// A membership-authority denial. `Display` is the client-visible reason.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChannelAuthzError {
    /// Actor holds no authority for this action.
    #[error("actor not authorized")]
    ActorNotAuthorized,
    /// Actor tried to grant `owner`/`admin` without holding it.
    #[error("only owners/admins may grant elevated roles")]
    ElevatedRoleGrantDenied,
    /// Actor tried to grant the write-only `writer` role (or change a writer's
    /// role) without being an owner or admin.
    #[error("only owners/admins may grant the writer role")]
    WriterGrantDenied,
    /// Actor tried to grant ownership or change an owner's role without being an owner.
    #[error("only owners may grant ownership or change an owner's role")]
    OwnershipChangeDenied,
    /// Actor tried to change an active member's role without being elevated.
    #[error("only owners/admins may change an active member's role")]
    RoleChangeDenied,
    /// Demoting the channel's only owner would orphan it.
    #[error("cannot demote the last owner — transfer ownership first")]
    LastOwnerDemotion,
    /// Actor is not an active member of the channel.
    #[error("actor is not an active member")]
    NotActiveMember,
    /// Removing the channel's only owner would orphan it (validator wording).
    #[error("cannot remove the last owner")]
    LastOwnerRemoval,
    /// Removing the channel's only owner would orphan it (applier wording).
    #[error("cannot remove the last owner — transfer ownership first")]
    LastOwnerRemovalTransferFirst,
    /// `owner_only` policy on an agent with no owner recorded.
    #[error("policy:owner_only — agent has no owner set")]
    PolicyOwnerOnlyNoOwner,
    /// `owner_only` policy and the actor is not the agent's owner.
    #[error("policy:owner_only — only the agent owner can add this agent")]
    PolicyOwnerOnlyDenied,
    /// `nobody` policy — the agent has opted out of third-party adds.
    #[error("policy:nobody — this agent has disabled external channel additions")]
    PolicyNobody,
    /// A guest or writer, or a non-member of an announce channel, tried to add
    /// someone else. Adding people is a full-channel write.
    #[error("only members can add people in this channel")]
    GuestCannotAdd,
    /// A non-member adding themselves asked for a role above the channel's
    /// `join_role`.
    #[error("joining this channel gives the guest role; ask a member to make you a member")]
    SelfJoinAboveJoinRole,
    /// The channel has `admin_adds` on and the actor is not an owner or
    /// admin.
    #[error("only owners and admins can add people to this channel")]
    AdminOnlyAdds,
}

impl From<MemberPutDenial> for ChannelAuthzError {
    fn from(denial: MemberPutDenial) -> Self {
        match denial {
            MemberPutDenial::NotAMember => Self::ActorNotAuthorized,
            MemberPutDenial::ElevatedRoleGrant => Self::ElevatedRoleGrantDenied,
            MemberPutDenial::WriterGrant => Self::WriterGrantDenied,
            MemberPutDenial::OwnershipChange => Self::OwnershipChangeDenied,
            MemberPutDenial::GuestCannotAdd => Self::GuestCannotAdd,
            MemberPutDenial::SelfJoinAboveJoinRole => Self::SelfJoinAboveJoinRole,
            MemberPutDenial::RoleChange => Self::RoleChangeDenied,
            MemberPutDenial::AdminOnlyAdds => Self::AdminOnlyAdds,
        }
    }
}

/// Whether `pubkey` is the channel's only remaining `owner`.
///
/// This is the single definition of last-owner protection. Every call site
/// that once restated it — kind:9000 demotion, kind:9001 self-removal,
/// kind:9022 leave, and the `handle_leave_request`
/// appliers — asks this one question and supplies its own wording.
///
/// `members` must already be filtered to *active* membership; both
/// `get_members` and `get_members_for_event_write` are, so a soft-removed
/// owner row never counts toward the roster.
pub fn is_sole_owner(members: &[MemberRecord], pubkey: &[u8]) -> bool {
    let mut owners = members.iter().filter(|m| m.role == "owner");
    let sole = matches!(owners.next(), Some(first) if first.pubkey == pubkey);
    sole && owners.next().is_none()
}

/// Decide whether `actor` may remove themselves from the channel.
///
/// Shared by kind:9001 self-removal and kind:9022 leave — they enforced
/// character-identical rules and messages before this seam existed.
pub fn decide_self_departure(
    members: &[MemberRecord],
    actor: &[u8],
) -> Result<(), ChannelAuthzError> {
    if !members.iter().any(|m| m.pubkey == actor) {
        return Err(ChannelAuthzError::NotActiveMember);
    }
    if is_sole_owner(members, actor) {
        return Err(ChannelAuthzError::LastOwnerRemoval);
    }
    Ok(())
}

/// The outcome of a kind:9000 membership-authority check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutUserDecision {
    /// Authorized outright. A self-add bypasses the target's agent
    /// `channel_add_policy` — you may always add yourself.
    Allow,
    /// Authorized so far; the caller must still load and evaluate the target's
    /// agent `channel_add_policy` via [`decide_channel_add_policy`].
    CheckAddPolicy,
}

/// Decide whether `actor` may add `target` to the channel, or change the role
/// `target` already holds (NIP-29 kind:9000 PUT_USER).
///
/// `actor_role` and `members` must come from an *active* membership read;
/// `requested_role` is `None` when the event carries no `role` tag, which
/// means "no role change requested" rather than "demote to member".
///
/// The database read for the target's agent channel-add policy stays with the
/// caller: this returns [`PutUserDecision::CheckAddPolicy`] when that read is
/// still required. It also returns the role the target would hold, so a
/// caller deciding several people in order can apply each to its roster.
#[allow(clippy::too_many_arguments)]
pub fn decide_put_user(
    visibility: &str,
    join_role: ChannelJoinRole,
    admin_adds: bool,
    actor_role: Option<MemberRole>,
    requested_role: Option<MemberRole>,
    members: &[MemberRecord],
    target: &[u8],
    actor: &[u8],
) -> Result<(PutUserDecision, MemberRole), ChannelAuthzError> {
    // The admission rules are defined once, in `decide_member_put`.
    // `add_member` applies them again under the channel's membership lock (it
    // also covers callers that skip this validator); deciding here too means
    // the client gets a real error instead of an OK for an event whose side
    // effect then fails. Re-adding at the same role stays idempotent — the
    // huddle bot-add path relies on that. `members` comes from a `removed_at
    // IS NULL` read, so a soft-removed row is deliberately not an "existing
    // member": its stored role is history, not live authority.
    let existing = members.iter().find(|m| m.pubkey == target);
    let role = decide_member_put(MemberPut {
        private: visibility == "private",
        join_role,
        admin_adds,
        actor_role,
        target_is_actor: target == actor,
        target_role: existing.map(|m| m.role.as_str()),
        requested: requested_role,
    })
    .map_err(ChannelAuthzError::from)?;
    if existing.is_some_and(|m| m.role == "owner")
        && role != MemberRole::Owner
        && is_sole_owner(members, target)
    {
        return Err(ChannelAuthzError::LastOwnerDemotion);
    }

    // Self-add: always allowed regardless of the target's agent policy.
    if target == actor {
        return Ok((PutUserDecision::Allow, role));
    }

    Ok((PutUserDecision::CheckAddPolicy, role))
}

/// Evaluate a target agent's `channel_add_policy` for a third-party add.
///
/// `policy` and `owner` come from `get_agent_channel_policy`; callers skip
/// this entirely when the target has no policy row, or when the add is a
/// self-add ([`PutUserDecision::Allow`]).
///
/// Unknown policy values allow. The database enum prevents them from being
/// stored, so this is defence in depth rather than reachable behaviour — if a
/// new value is added to the enum, extend this match.
pub fn decide_channel_add_policy(
    policy: &str,
    owner: Option<&[u8]>,
    actor: &[u8],
) -> Result<(), ChannelAuthzError> {
    match policy {
        "owner_only" => {
            let owner = owner.ok_or(ChannelAuthzError::PolicyOwnerOnlyNoOwner)?;
            if actor != owner {
                return Err(ChannelAuthzError::PolicyOwnerOnlyDenied);
            }
            Ok(())
        }
        "nobody" => Err(ChannelAuthzError::PolicyNobody),
        _ => Ok(()),
    }
}

/// What authority `actor` holds to remove *somebody else* (kind:9001).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOtherDecision {
    /// Channel owner, or an admin removing a non-owner.
    Allow,
    /// An active non-elevated member. The caller checks whether they own the
    /// target agent or have an active admin delegation.
    CheckAgentOwner,
    /// An admin or member removing an owner. Allowed only when the actor is
    /// the target agent's verified owner; an admin delegation is not enough.
    CheckOwnsOwnerAgent,
    /// Not an active member, a writer (who may only leave), or a guest or bot
    /// removing an owner.
    Deny,
}

/// Classify `actor`'s authority to remove another member (NIP-29 kind:9001).
pub fn classify_remove_other(
    members: &[MemberRecord],
    actor: &[u8],
    target: &[u8],
) -> RemoveOtherDecision {
    match members.iter().find(|m| m.pubkey == actor) {
        Some(m)
            if m.role != "owner"
                && members
                    .iter()
                    .any(|m| m.pubkey == target && m.role == "owner") =>
        {
            match m.role.as_str() {
                "admin" | "member" => RemoveOtherDecision::CheckOwnsOwnerAgent,
                _ => RemoveOtherDecision::Deny,
            }
        }
        Some(m) if m.role == "owner" || m.role == "admin" => RemoveOtherDecision::Allow,
        // A writer may leave, not remove anyone, even an agent it owns.
        Some(m) if m.role == "writer" => RemoveOtherDecision::Deny,
        Some(_) => RemoveOtherDecision::CheckAgentOwner,
        None => RemoveOtherDecision::Deny,
    }
}

/// The channel facts a kind:9000 or kind:9021 decision reads, from one read
/// of the channel row.
#[derive(Debug, Clone, Copy)]
pub struct PutChannel<'a> {
    /// `"open"` or `"private"`.
    pub visibility: &'a str,
    /// The channel's `join_role`.
    pub join_role: ChannelJoinRole,
    /// Whether only owners and admins may add people.
    pub admin_adds: bool,
    /// Whether the channel is a group, whose members are people.
    pub group: bool,
}

/// Decide whether `actor` may put `target` in the channel at `requested` (a
/// kind:9000 for one person, or a kind:9021 where `target` is `actor`), and
/// the role they would hold. `members` is the active roster. `group_owner` is
/// the target's recorded owner (from `get_agent_channel_policies`), read only
/// in a group, where nobody may be an agent. `invite_refusal` is the target's
/// entry in `channel_invite_refusals`, the agent add policy and delegation
/// check, `None` when there is none (a self-add never has one). Every caller
/// that decides a person is added goes through here: the order is the group's
/// rules, then the admission rules, then the invite refusal.
///
/// The error is the client-visible reason. Applying a result to the roster
/// is the caller's: the ordinary kind:9000 folds each allowed person in as
/// `put_members` writes them, a request does not.
pub fn decide_put_target(
    channel: &PutChannel<'_>,
    members: &[MemberRecord],
    actor: &[u8],
    target: &[u8],
    requested: Option<MemberRole>,
    group_owner: Option<&[u8]>,
    invite_refusal: Option<&str>,
) -> Result<MemberRole, String> {
    if channel.group {
        if let Some(error) = super::groups::put_error(requested, group_owner) {
            return Err(error.to_owned());
        }
    }
    let actor_role: Option<MemberRole> = members
        .iter()
        .find(|m| m.pubkey == actor)
        .and_then(|m| m.role.parse().ok());
    let (_, role) = decide_put_user(
        channel.visibility,
        channel.join_role,
        channel.admin_adds,
        actor_role,
        requested,
        members,
        target,
        actor,
    )
    .map_err(|denied| denied.to_string())?;
    match invite_refusal {
        Some(reason) => Err(reason.to_owned()),
        None => Ok(role),
    }
}

/// What a kind:9001 or kind:9022 asks of the caller once the roster has
/// decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveTarget {
    /// The roster alone allows it.
    Allow,
    /// Allowed only if `actor` owns the target agent, which the caller
    /// confirms with a database read.
    CheckAgentOwner,
    /// The target holds the owner role: allowed only if `actor` is the
    /// target agent's verified owner (never a delegate), which the caller
    /// confirms with a database read.
    CheckOwnsOwnerAgent,
}

/// Decide whether `actor` may remove `target` from the channel: a person
/// removing themselves is a departure ([`decide_self_departure`]), anyone
/// else is [`classify_remove_other`]. Shared by the ordinary kind:9001 and by
/// a removal stored as a request.
pub fn decide_remove_target(
    members: &[MemberRecord],
    actor: &[u8],
    target: &[u8],
) -> Result<RemoveTarget, ChannelAuthzError> {
    if target == actor {
        decide_self_departure(members, actor)?;
        return Ok(RemoveTarget::Allow);
    }
    match classify_remove_other(members, actor, target) {
        RemoveOtherDecision::Allow => Ok(RemoveTarget::Allow),
        RemoveOtherDecision::CheckAgentOwner => Ok(RemoveTarget::CheckAgentOwner),
        RemoveOtherDecision::CheckOwnsOwnerAgent => Ok(RemoveTarget::CheckOwnsOwnerAgent),
        // Non-members fall here. We intentionally do NOT check
        // is_agent_owner for non-members: you must be in the channel to
        // remove anyone, even your own bot.
        RemoveOtherDecision::Deny => Err(ChannelAuthzError::ActorNotAuthorized),
    }
}

/// Why a person can't join a channel by themselves. `Display` is the
/// client-visible reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SelfJoinRefusal {
    /// Only open channels allow a self-join.
    #[error("channel is private — request an invitation")]
    Private,
    /// An archived channel takes no new members.
    #[error("channel is archived")]
    Archived,
    /// The channel has `admin_adds` on.
    #[error("only owners and admins can add people to this channel")]
    AdminAdds,
}

/// First gate of a self-join: the channel is open and not archived.
pub fn self_join_open(visibility: &str, archived: bool) -> Result<(), SelfJoinRefusal> {
    if visibility != "open" {
        return Err(SelfJoinRefusal::Private);
    }
    if archived {
        return Err(SelfJoinRefusal::Archived);
    }
    Ok(())
}

/// Second gate of a self-join, after an already-active member has been let
/// through (an active member's join changes nothing, so `admin_adds` doesn't
/// refuse it): `admin_adds` refuses everyone else.
pub fn self_join_admission(admin_adds: bool) -> Result<(), SelfJoinRefusal> {
    if admin_adds {
        return Err(SelfJoinRefusal::AdminAdds);
    }
    Ok(())
}

/// What [`decide_self_join`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfJoin {
    /// The person already has an active row (a writer included): a join
    /// changes nothing.
    AlreadyMember,
    /// The person may be put in the channel, which still decides the role and
    /// its other admission rules ([`decide_put_target`]).
    May,
}

/// [`self_join_open`], the already-active shortcut, then
/// [`self_join_admission`], for a caller that already holds the roster. The
/// ordinary join runs the same three steps with its own reads between them.
pub fn decide_self_join(
    visibility: &str,
    archived: bool,
    admin_adds: bool,
    already_active: bool,
) -> Result<SelfJoin, SelfJoinRefusal> {
    self_join_open(visibility, archived)?;
    if already_active {
        return Ok(SelfJoin::AlreadyMember);
    }
    self_join_admission(admin_adds)?;
    Ok(SelfJoin::May)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use uuid::Uuid;

    /// Build a member roster from `(pubkey_byte, role)` pairs.
    fn roster(entries: &[(u8, &str)]) -> Vec<MemberRecord> {
        let channel_id = Uuid::new_v4();
        entries
            .iter()
            .map(|(tag, role)| MemberRecord {
                channel_id,
                pubkey: vec![*tag; 32],
                role: (*role).to_string(),
                joined_at: Utc::now(),
                invited_by: None,
                removed_at: None,
            })
            .collect()
    }

    fn pk(tag: u8) -> Vec<u8> {
        vec![tag; 32]
    }

    /// A roster literal: `(pubkey_tag, role)` pairs.
    type Roster<'a> = &'a [(u8, &'a str)];
    /// `(roster, subject, expected)`.
    type SoleOwnerCase<'a> = (Roster<'a>, u8, bool);
    /// `(roster, actor, expected_error)`.
    type DepartureCase<'a> = (Roster<'a>, u8, Option<ChannelAuthzError>);
    /// `(roster, actor, target, expected_decision)`.
    type RemoveOtherCase<'a> = (Roster<'a>, u8, u8, RemoveOtherDecision);
    /// `(policy, owner_tag, actor, expected_error)`.
    type AddPolicyCase<'a> = (&'a str, Option<u8>, u8, Option<ChannelAuthzError>);

    /// The single definition of last-owner protection, over the full shape
    /// space the five former call sites covered.
    #[test]
    fn sole_owner_table() {
        let cases: &[SoleOwnerCase] = &[
            // Only owner, and it is the subject.
            (&[(1, "owner")], 1, true),
            (&[(1, "owner"), (2, "member")], 1, true),
            (&[(1, "owner"), (2, "admin"), (3, "bot")], 1, true),
            // Only owner, but the subject is somebody else.
            (&[(1, "owner"), (2, "member")], 2, false),
            (&[(1, "owner")], 2, false),
            // Two owners: neither is sole.
            (&[(1, "owner"), (2, "owner")], 1, false),
            (&[(1, "owner"), (2, "owner")], 2, false),
            (&[(1, "owner"), (2, "owner"), (3, "member")], 3, false),
            // No owners at all.
            (&[(1, "member"), (2, "admin")], 1, false),
            (&[], 1, false),
            // An admin is not an owner.
            (&[(1, "admin")], 1, false),
        ];

        for (entries, subject, expected) in cases {
            let members = roster(entries);
            assert_eq!(
                is_sole_owner(&members, &pk(*subject)),
                *expected,
                "roster {entries:?} subject {subject}"
            );
        }
    }

    /// kind:9001 self-removal and kind:9022 leave share one rule: the actor
    /// must be an active member, and must not be the channel's only owner.
    #[test]
    fn self_departure_table() {
        let cases: &[DepartureCase] = &[
            // Non-member cannot leave.
            (&[(1, "owner")], 9, Some(ChannelAuthzError::NotActiveMember)),
            (&[], 1, Some(ChannelAuthzError::NotActiveMember)),
            // Sole owner is pinned.
            (
                &[(1, "owner"), (2, "member")],
                1,
                Some(ChannelAuthzError::LastOwnerRemoval),
            ),
            (
                &[(1, "owner")],
                1,
                Some(ChannelAuthzError::LastOwnerRemoval),
            ),
            // Co-owner may leave.
            (&[(1, "owner"), (2, "owner")], 1, None),
            // Non-owner roles may always leave.
            (&[(1, "owner"), (2, "member")], 2, None),
            (&[(1, "owner"), (2, "admin")], 2, None),
            (&[(1, "owner"), (2, "bot")], 2, None),
            (&[(1, "owner"), (2, "guest")], 2, None),
        ];

        for (entries, actor, expected) in cases {
            let members = roster(entries);
            assert_eq!(
                decide_self_departure(&members, &pk(*actor)).err(),
                *expected,
                "roster {entries:?} actor {actor}"
            );
        }
    }

    /// kind:9000 authorization, over visibility × actor role × requested role
    /// × existing-target shape. Ordering matters: the private-channel gates
    /// run before the role-change gates, which run before the self-add
    /// shortcut.
    #[test]
    fn put_user_table() {
        use ChannelAuthzError as E;
        use MemberRole::{Admin, Bot, Guest, Member, Owner, Writer};
        use PutUserDecision::{Allow, CheckAddPolicy};

        // (visibility, roster, actor, actor_role, target, requested_role, expected)
        type Case<'a> = (
            &'a str,
            &'a [(u8, &'a str)],
            u8,
            Option<MemberRole>,
            u8,
            Option<MemberRole>,
            Result<PutUserDecision, E>,
        );
        let cases: &[Case] = &[
            // ── Private channels require the actor to be an active member ──
            (
                "private",
                &[(1, "owner")],
                9,
                None,
                5,
                Some(Member),
                Err(E::ActorNotAuthorized),
            ),
            // Even a self-add cannot bootstrap membership into a private channel.
            (
                "private",
                &[(1, "owner")],
                9,
                None,
                9,
                None,
                Err(E::ActorNotAuthorized),
            ),
            // ── Private: only elevated actors may grant elevated roles ──
            (
                "private",
                &[(1, "owner"), (2, "member")],
                2,
                Some(Member),
                5,
                Some(Admin),
                Err(E::ElevatedRoleGrantDenied),
            ),
            (
                "private",
                &[(1, "owner"), (2, "member")],
                2,
                Some(Member),
                5,
                Some(Owner),
                Err(E::ElevatedRoleGrantDenied),
            ),
            // An elevated actor may grant an elevated role.
            (
                "private",
                &[(1, "owner")],
                1,
                Some(Owner),
                5,
                Some(Admin),
                Ok(CheckAddPolicy),
            ),
            (
                "private",
                &[(1, "owner"), (2, "admin")],
                2,
                Some(Admin),
                5,
                Some(Admin),
                Ok(CheckAddPolicy),
            ),
            // A plain member may still add an ordinary member to a private channel.
            (
                "private",
                &[(1, "owner"), (2, "member")],
                2,
                Some(Member),
                5,
                Some(Member),
                Ok(CheckAddPolicy),
            ),
            // ── Open channels skip the membership gate; elevated grants stay elevated-only ──
            (
                "open",
                &[(1, "owner")],
                9,
                None,
                5,
                Some(Member),
                Ok(CheckAddPolicy),
            ),
            (
                "open",
                &[(1, "owner")],
                9,
                None,
                5,
                Some(Admin),
                Err(E::ElevatedRoleGrantDenied),
            ),
            // ── Changing an ACTIVE member's role is privileged on every visibility ──
            (
                "open",
                &[(1, "owner"), (2, "member")],
                9,
                None,
                2,
                Some(Admin),
                Err(E::RoleChangeDenied),
            ),
            (
                "open",
                &[(1, "owner"), (2, "member"), (3, "member")],
                3,
                Some(Member),
                2,
                Some(Admin),
                Err(E::RoleChangeDenied),
            ),
            // Demotion is privileged in the same way as promotion.
            (
                "open",
                &[(1, "owner"), (2, "admin"), (3, "member")],
                3,
                Some(Member),
                2,
                Some(Member),
                Err(E::RoleChangeDenied),
            ),
            // An elevated actor may change roles.
            (
                "open",
                &[(1, "owner"), (2, "member")],
                1,
                Some(Owner),
                2,
                Some(Admin),
                Ok(CheckAddPolicy),
            ),
            // ── Last-owner demotion guard ──
            // The sole owner demoting themselves.
            (
                "open",
                &[(1, "owner"), (2, "member")],
                1,
                Some(Owner),
                1,
                Some(Member),
                Err(E::LastOwnerDemotion),
            ),
            // An admin cannot demote even one of multiple owners; the
            // ownership boundary applies before the last-owner guard.
            (
                "open",
                &[(1, "owner"), (2, "admin"), (3, "owner")],
                2,
                Some(Admin),
                1,
                Some(Member),
                Err(E::OwnershipChangeDenied),
            ),
            // With a co-owner present the demotion is allowed.
            (
                "open",
                &[(1, "owner"), (2, "owner")],
                1,
                Some(Owner),
                2,
                Some(Member),
                Ok(CheckAddPolicy),
            ),
            // Owner → Owner is not a demotion, so the guard does not fire; it is
            // also not a role change, so it short-circuits as idempotent.
            (
                "open",
                &[(1, "owner")],
                1,
                Some(Owner),
                1,
                Some(Owner),
                Ok(Allow),
            ),
            // ── Re-adding at the same role stays idempotent (huddle bot path) ──
            (
                "open",
                &[(1, "owner"), (2, "bot")],
                9,
                None,
                2,
                Some(MemberRole::Bot),
                Ok(CheckAddPolicy),
            ),
            // An absent role tag requests no change, so the role-change gate
            // never fires even for an unprivileged actor.
            (
                "open",
                &[(1, "owner"), (2, "member")],
                9,
                None,
                2,
                None,
                Ok(CheckAddPolicy),
            ),
            // ── Self-add short-circuits the agent channel-add policy ──
            ("open", &[(1, "owner")], 9, None, 9, Some(Guest), Ok(Allow)),
            ("open", &[(1, "owner")], 9, None, 9, None, Ok(Allow)),
            // ── A joiner may ask for `join_role` (here `member`) or lower ──
            ("open", &[(1, "owner")], 9, None, 9, Some(Member), Ok(Allow)),
            ("open", &[(1, "owner")], 9, None, 9, Some(Bot), Ok(Allow)),
            (
                "open",
                &[(1, "owner")],
                9,
                None,
                9,
                Some(Admin),
                Err(E::SelfJoinAboveJoinRole),
            ),
            // A non-member may still add someone else with an ordinary role.
            (
                "open",
                &[(1, "owner")],
                9,
                None,
                5,
                Some(Member),
                Ok(CheckAddPolicy),
            ),
            // A guest cannot promote themselves.
            (
                "open",
                &[(1, "owner"), (2, "guest")],
                2,
                Some(Guest),
                2,
                Some(Member),
                Err(E::RoleChangeDenied),
            ),
            // A member may promote a guest to member, as they may add a new
            // member, on both visibilities.
            (
                "open",
                &[(1, "owner"), (2, "guest"), (3, "member")],
                3,
                Some(Member),
                2,
                Some(Member),
                Ok(CheckAddPolicy),
            ),
            (
                "private",
                &[(1, "owner"), (2, "guest"), (3, "member")],
                3,
                Some(Member),
                2,
                Some(Member),
                Ok(CheckAddPolicy),
            ),
            // ...but not to admin, and a guest cannot promote another guest
            // or add anyone.
            (
                "open",
                &[(1, "owner"), (2, "guest"), (3, "member")],
                3,
                Some(Member),
                2,
                Some(Admin),
                Err(E::RoleChangeDenied),
            ),
            (
                "open",
                &[(1, "owner"), (2, "guest"), (3, "guest")],
                3,
                Some(Guest),
                2,
                Some(Member),
                Err(E::GuestCannotAdd),
            ),
            // A non-member cannot promote a guest, although they may add a
            // new member to an open channel.
            (
                "open",
                &[(1, "owner"), (2, "guest")],
                9,
                None,
                2,
                Some(Member),
                Err(E::RoleChangeDenied),
            ),
            (
                "open",
                &[(1, "owner"), (2, "member")],
                2,
                Some(Member),
                2,
                Some(Member),
                Ok(Allow),
            ),
            (
                "private",
                &[(1, "owner"), (2, "member")],
                2,
                Some(Member),
                2,
                None,
                Ok(Allow),
            ),
            // ── Writer: only an owner or admin grants it, nobody joins as one,
            // and a writer adds nobody and changes no role ──
            (
                "private",
                &[(1, "owner"), (2, "admin")],
                2,
                Some(Admin),
                9,
                Some(Writer),
                Ok(CheckAddPolicy),
            ),
            (
                "private",
                &[(1, "owner"), (2, "member")],
                2,
                Some(Member),
                9,
                Some(Writer),
                Err(E::WriterGrantDenied),
            ),
            (
                "private",
                &[(1, "owner"), (2, "member"), (3, "member")],
                2,
                Some(Member),
                3,
                Some(Writer),
                Err(E::WriterGrantDenied),
            ),
            (
                "private",
                &[(1, "owner"), (2, "member"), (3, "writer")],
                2,
                Some(Member),
                3,
                Some(Member),
                Err(E::RoleChangeDenied),
            ),
            (
                "private",
                &[(1, "owner"), (2, "admin"), (3, "writer")],
                2,
                Some(Admin),
                3,
                Some(Member),
                Ok(CheckAddPolicy),
            ),
            (
                "open",
                &[(1, "owner")],
                9,
                None,
                9,
                Some(Writer),
                Err(E::WriterGrantDenied),
            ),
            (
                "open",
                &[(1, "owner"), (2, "writer")],
                2,
                Some(Writer),
                2,
                Some(Member),
                Err(E::RoleChangeDenied),
            ),
            (
                "open",
                &[(1, "owner"), (2, "writer")],
                2,
                Some(Writer),
                9,
                Some(Member),
                Err(E::GuestCannotAdd),
            ),
            (
                "private",
                &[(1, "owner"), (2, "writer"), (3, "guest")],
                2,
                Some(Writer),
                3,
                Some(Member),
                Err(E::GuestCannotAdd),
            ),
            // A writer keeps its role when it re-adds itself with no role tag.
            (
                "private",
                &[(1, "owner"), (2, "writer")],
                2,
                Some(Writer),
                2,
                None,
                Ok(Allow),
            ),
        ];

        for (visibility, entries, actor, actor_role, target, requested_role, expected) in cases {
            let members = roster(entries);
            assert_eq!(
                decide_put_user(
                    visibility,
                    ChannelJoinRole::Member,
                    false,
                    *actor_role,
                    *requested_role,
                    &members,
                    &pk(*target),
                    &pk(*actor),
                )
                .map(|(decision, _)| decision),
                *expected,
                "visibility {visibility} roster {entries:?} actor {actor} target {target} requested {requested_role:?}"
            );
        }
    }

    /// Adding someone else is a write: guests never may, and non-members
    /// may only where joining gives `member`. A joiner may ask for
    /// `join_role` or lower.
    #[test]
    fn join_role_put_user_table() {
        use ChannelAuthzError as E;
        use ChannelJoinRole as J;
        use MemberRole::*;
        use PutUserDecision::{Allow, CheckAddPolicy};
        // (join_role, actor_role, target, requested, expected); actor is 9,
        // and the roster is an owner (1) plus the actor's own row, if any.
        type Case = (
            ChannelJoinRole,
            Option<MemberRole>,
            u8,
            Option<MemberRole>,
            Result<PutUserDecision, ChannelAuthzError>,
        );
        let cases: &[Case] = &[
            // Writers add people in both kinds of channel.
            (J::Guest, Some(Member), 5, Some(Member), Ok(CheckAddPolicy)),
            (J::Guest, Some(Bot), 5, None, Ok(CheckAddPolicy)),
            (J::Member, Some(Member), 5, Some(Guest), Ok(CheckAddPolicy)),
            // A guest cannot add anyone, in any channel.
            (
                J::Guest,
                Some(Guest),
                5,
                Some(Guest),
                Err(E::GuestCannotAdd),
            ),
            (
                J::Member,
                Some(Guest),
                5,
                Some(Member),
                Err(E::GuestCannotAdd),
            ),
            (J::Member, Some(Guest), 5, None, Err(E::GuestCannotAdd)),
            // A non-member may add others only where joining gives member.
            (J::Member, None, 5, Some(Member), Ok(CheckAddPolicy)),
            (J::Guest, None, 5, Some(Guest), Err(E::GuestCannotAdd)),
            (J::Guest, None, 5, None, Err(E::GuestCannotAdd)),
            // A non-member joining an announce channel gets guest only.
            (J::Guest, None, 9, None, Ok(Allow)),
            (J::Guest, None, 9, Some(Guest), Ok(Allow)),
            (
                J::Guest,
                None,
                9,
                Some(Member),
                Err(E::SelfJoinAboveJoinRole),
            ),
            (J::Guest, None, 9, Some(Bot), Err(E::SelfJoinAboveJoinRole)),
            (
                J::Guest,
                None,
                9,
                Some(Admin),
                Err(E::SelfJoinAboveJoinRole),
            ),
            // A guest cannot promote themselves; re-adding at guest is a no-op.
            (
                J::Guest,
                Some(Guest),
                9,
                Some(Member),
                Err(E::RoleChangeDenied),
            ),
            (
                J::Member,
                Some(Guest),
                9,
                Some(Member),
                Err(E::RoleChangeDenied),
            ),
            (J::Guest, Some(Guest), 9, Some(Guest), Ok(Allow)),
        ];
        for (join_role, actor_role, target, requested, expected) in cases {
            let mut entries = vec![(1, "owner")];
            if let Some(role) = actor_role {
                entries.push((9, role.as_str()));
            }
            let members = roster(&entries);
            assert_eq!(
                decide_put_user(
                    "open",
                    *join_role,
                    false,
                    *actor_role,
                    *requested,
                    &members,
                    &pk(*target),
                    &pk(9),
                )
                .map(|(decision, _)| decision),
                *expected,
                "join_role {join_role} actor {actor_role:?} target {target} requested {requested:?}"
            );
        }
    }

    /// A writer adding people sees one reason for every person a kind:9000
    /// names, whether or not that person has a row, so a probe of several `p`
    /// tags in one event learns nothing about the roster. The reason is the
    /// client-visible text.
    ///
    /// Mutation: decide the elevated-grant rule before the may-add rule in
    /// `buzz_core::channel::decide_member_put` and an `admin` request for an
    /// absent person is refused with a different reason than for a present one.
    #[test]
    fn a_writer_adding_people_gets_one_reason_for_everyone_named() {
        use MemberRole::*;
        // Present: an owner, an admin, a member, a guest and another writer.
        // Absent: 20 and 21. The writer is 9.
        let members = roster(&[
            (1, "owner"),
            (2, "admin"),
            (3, "member"),
            (4, "guest"),
            (5, "writer"),
            (9, "writer"),
        ]);
        for (admin_adds, requested) in [false, true].into_iter().flat_map(|admin_adds| {
            [None, Some(Guest), Some(Member), Some(Admin), Some(Owner)]
                .map(|requested| (admin_adds, requested))
        }) {
            let reasons: Vec<String> = [1, 2, 3, 4, 5, 20, 21]
                .into_iter()
                .map(|target| {
                    decide_put_user(
                        "private",
                        ChannelJoinRole::Member,
                        admin_adds,
                        Some(Writer),
                        requested,
                        &members,
                        &pk(target),
                        &pk(9),
                    )
                    .expect_err("a writer adds nobody")
                    .to_string()
                })
                .collect();
            assert!(
                reasons.iter().all(|reason| *reason == reasons[0]),
                "admin_adds {admin_adds} requested {requested:?}: {reasons:?}"
            );
            assert_eq!(
                reasons[0],
                ChannelAuthzError::GuestCannotAdd.to_string(),
                "admin_adds {admin_adds} requested {requested:?}"
            );
        }
    }

    /// The target's agent `channel_add_policy`, evaluated for a third-party
    /// add. Self-adds never reach here.
    #[test]
    fn channel_add_policy_table() {
        use ChannelAuthzError as E;

        // (policy, owner, actor, expected)
        let cases: &[AddPolicyCase] = &[
            // "anyone" allows any actor.
            ("anyone", None, 7, None),
            ("anyone", Some(1), 7, None),
            // "nobody" blocks every actor, including the agent's own owner.
            ("nobody", Some(7), 7, Some(E::PolicyNobody)),
            ("nobody", None, 7, Some(E::PolicyNobody)),
            // "owner_only" admits exactly the configured owner.
            ("owner_only", Some(7), 7, None),
            ("owner_only", Some(1), 7, Some(E::PolicyOwnerOnlyDenied)),
            // "owner_only" with no owner recorded is a misconfiguration, and
            // fails closed with its own distinct message.
            ("owner_only", None, 7, Some(E::PolicyOwnerOnlyNoOwner)),
            // Unknown values fall through to allow; the DB enum prevents them
            // from being stored, so this is defence in depth.
            ("something_new", None, 7, None),
            ("", None, 7, None),
        ];

        for (policy, owner, actor, expected) in cases {
            let owner_bytes = owner.map(pk);
            assert_eq!(
                decide_channel_add_policy(policy, owner_bytes.as_deref(), &pk(*actor)).err(),
                *expected,
                "policy {policy} owner {owner:?} actor {actor}"
            );
        }
    }

    /// kind:9001 removal of somebody else. A plain member is not denied
    /// outright — they may still own the target agent, which requires a
    /// database read the caller performs.
    #[test]
    fn remove_other_table() {
        use RemoveOtherDecision::{Allow, CheckAgentOwner, CheckOwnsOwnerAgent, Deny};

        let cases: &[RemoveOtherCase] = &[
            // Owners manage any target; admins manage non-owners.
            (&[(1, "owner"), (2, "owner")], 1, 2, Allow),
            (&[(1, "owner"), (2, "admin")], 1, 2, Allow),
            (&[(1, "admin"), (2, "member")], 1, 2, Allow),
            (&[(1, "admin"), (2, "admin")], 1, 2, Allow),
            // An admin or member may remove an owner only as its agent's
            // owner; a guest or bot never may.
            (
                &[(1, "admin"), (2, "owner"), (3, "owner")],
                1,
                2,
                CheckOwnsOwnerAgent,
            ),
            (&[(1, "member"), (2, "owner")], 1, 2, CheckOwnsOwnerAgent),
            (&[(1, "guest"), (2, "owner")], 1, 2, Deny),
            (&[(1, "bot"), (2, "owner")], 1, 2, Deny),
            // A writer may leave, not remove anyone, even an agent it owns.
            (&[(1, "writer"), (2, "bot")], 1, 2, Deny),
            (&[(1, "writer"), (2, "member")], 1, 2, Deny),
            (&[(1, "writer"), (2, "owner")], 1, 2, Deny),
            // The same answer for a target with no row: a writer's removal
            // attempt does not reveal who is in the channel.
            (&[(1, "writer"), (2, "member")], 1, 9, Deny),
            // A plain member, guest, or bot may only remove an agent they own.
            (&[(1, "member"), (2, "bot")], 1, 2, CheckAgentOwner),
            (&[(1, "guest"), (2, "bot")], 1, 2, CheckAgentOwner),
            (&[(1, "bot"), (2, "bot")], 1, 2, CheckAgentOwner),
            // Non-members are denied without an agent-owner read: you must be
            // in the channel to remove anyone, even your own bot.
            (&[(1, "owner")], 9, 1, Deny),
            (&[], 9, 1, Deny),
        ];

        for (entries, actor, target, expected) in cases {
            let members = roster(entries);
            assert_eq!(
                classify_remove_other(&members, &pk(*actor), &pk(*target)),
                *expected,
                "roster {entries:?} actor {actor} target {target}"
            );
        }
    }

    /// The wire contract: these strings reach NIP-29 clients verbatim, and the
    /// two last-owner phrasings are deliberately distinct.
    #[test]
    fn error_strings_are_the_wire_contract() {
        let cases = [
            (
                ChannelAuthzError::ActorNotAuthorized,
                "actor not authorized",
            ),
            (
                ChannelAuthzError::ElevatedRoleGrantDenied,
                "only owners/admins may grant elevated roles",
            ),
            (
                ChannelAuthzError::RoleChangeDenied,
                "only owners/admins may change an active member's role",
            ),
            (
                ChannelAuthzError::OwnershipChangeDenied,
                "only owners may grant ownership or change an owner's role",
            ),
            (
                ChannelAuthzError::LastOwnerDemotion,
                "cannot demote the last owner — transfer ownership first",
            ),
            (
                ChannelAuthzError::NotActiveMember,
                "actor is not an active member",
            ),
            (
                ChannelAuthzError::LastOwnerRemoval,
                "cannot remove the last owner",
            ),
            (
                ChannelAuthzError::LastOwnerRemovalTransferFirst,
                "cannot remove the last owner — transfer ownership first",
            ),
            (
                ChannelAuthzError::PolicyOwnerOnlyNoOwner,
                "policy:owner_only — agent has no owner set",
            ),
            (
                ChannelAuthzError::PolicyOwnerOnlyDenied,
                "policy:owner_only — only the agent owner can add this agent",
            ),
            (
                ChannelAuthzError::PolicyNobody,
                "policy:nobody — this agent has disabled external channel additions",
            ),
            (
                ChannelAuthzError::GuestCannotAdd,
                "only members can add people in this channel",
            ),
            (
                ChannelAuthzError::SelfJoinAboveJoinRole,
                "joining this channel gives the guest role; ask a member to make you a member",
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
        }
    }
    fn open_channel(admin_adds: bool, group: bool) -> PutChannel<'static> {
        PutChannel {
            visibility: "open",
            join_role: ChannelJoinRole::Member,
            admin_adds,
            group,
        }
    }

    const REFUSAL: &str = "policy:nobody — this agent has disabled external channel additions";

    /// One decision for adding a person: a group's people-only rule first,
    /// then the admission rules, then the target's invite refusal. A missing
    /// refusal (a self-add has none) allows.
    /// Mutations: drop the group rule, or ignore the invite refusal, or run it
    /// before the admission rules → a row goes RED.
    #[test]
    fn put_target_decides_in_one_order() {
        let members = roster(&[(1, "owner"), (2, "member")]);
        let (owner, member, new) = (pk(1), pk(2), pk(9));
        let channel = open_channel(false, false);
        // A member adds a new person at the join role.
        assert_eq!(
            decide_put_target(&channel, &members, &member, &new, None, None, None),
            Ok(MemberRole::Member)
        );
        // An invite refusal is the reason, verbatim.
        assert_eq!(
            decide_put_target(&channel, &members, &member, &new, None, None, Some(REFUSAL)),
            Err(REFUSAL.to_owned())
        );
        // A group adds people only: an agent (a recorded owner) or the bot or
        // writer role is refused before the admission rules run, and before
        // the invite refusal.
        let group = open_channel(false, true);
        let agent_owner = pk(5);
        assert_eq!(
            decide_put_target(
                &group,
                &members,
                &owner,
                &new,
                None,
                Some(&agent_owner),
                Some(REFUSAL)
            ),
            Err(crate::handlers::groups::GROUP_PEOPLE_ONLY.to_owned())
        );
        assert_eq!(
            decide_put_target(
                &group,
                &members,
                &owner,
                &new,
                Some(MemberRole::Bot),
                None,
                None
            ),
            Err(crate::handlers::groups::GROUP_PEOPLE_ONLY.to_owned())
        );
        assert_eq!(
            decide_put_target(
                &group,
                &members,
                &owner,
                &new,
                Some(MemberRole::Writer),
                None,
                None
            ),
            Err(crate::handlers::groups::GROUP_NO_WRITERS.to_owned())
        );
        assert_eq!(
            decide_put_target(&group, &members, &owner, &new, None, None, None),
            Ok(MemberRole::Member)
        );
        // admin_adds: only an owner or admin admits anyone, and that outranks
        // the invite refusal.
        let admin_adds = open_channel(true, false);
        assert_eq!(
            decide_put_target(
                &admin_adds,
                &members,
                &member,
                &new,
                None,
                None,
                Some(REFUSAL)
            ),
            Err(ChannelAuthzError::AdminOnlyAdds.to_string())
        );
        assert_eq!(
            decide_put_target(&admin_adds, &members, &owner, &new, None, None, None),
            Ok(MemberRole::Member)
        );
        // The last owner can't be demoted.
        assert_eq!(
            decide_put_target(
                &channel,
                &members,
                &owner,
                &owner,
                Some(MemberRole::Member),
                None,
                None
            ),
            Err(ChannelAuthzError::LastOwnerDemotion.to_string())
        );
    }

    /// A person removes themselves as a departure; anyone else is classified
    /// by the actor's authority. Non-members and writers can't remove others.
    /// Mutation: return `Allow` for `Deny`, or skip the self-departure rule
    /// → a row goes RED.
    #[test]
    fn remove_target_decides_self_and_others() {
        let members = roster(&[
            (1, "owner"),
            (2, "admin"),
            (3, "member"),
            (4, "writer"),
            (5, "owner"),
            (6, "guest"),
        ]);
        let cases: &[(u8, u8, Result<RemoveTarget, ChannelAuthzError>)] = &[
            (3, 3, Ok(RemoveTarget::Allow)),
            (9, 9, Err(ChannelAuthzError::NotActiveMember)),
            (1, 2, Ok(RemoveTarget::Allow)),
            (2, 3, Ok(RemoveTarget::Allow)),
            (3, 9, Ok(RemoveTarget::CheckAgentOwner)),
            (3, 1, Ok(RemoveTarget::CheckOwnsOwnerAgent)),
            (2, 1, Ok(RemoveTarget::CheckOwnsOwnerAgent)),
            (6, 1, Err(ChannelAuthzError::ActorNotAuthorized)),
            (4, 3, Err(ChannelAuthzError::ActorNotAuthorized)),
            (9, 3, Err(ChannelAuthzError::ActorNotAuthorized)),
        ];
        for (actor, target, expected) in cases {
            assert_eq!(
                decide_remove_target(&members, &pk(*actor), &pk(*target)),
                *expected,
                "actor {actor} removes {target}"
            );
        }
        let sole = roster(&[(1, "owner"), (3, "member")]);
        assert_eq!(
            decide_remove_target(&sole, &pk(1), &pk(1)),
            Err(ChannelAuthzError::LastOwnerRemoval)
        );
    }

    /// The self-join gates run in one order: open, not archived, an active
    /// person is let through, then `admin_adds` refuses the rest.
    /// Mutation: test `admin_adds` before the already-active shortcut, or
    /// archived before private → a row goes RED.
    #[test]
    fn a_self_join_is_gated_in_order() {
        use SelfJoinRefusal::{AdminAdds, Archived, Private};
        let cases = [
            // visibility, archived, admin_adds, already active, expected
            ("open", false, false, false, Ok(SelfJoin::May)),
            ("open", false, false, true, Ok(SelfJoin::AlreadyMember)),
            ("private", false, false, false, Err(Private)),
            ("private", true, true, true, Err(Private)),
            ("open", true, true, true, Err(Archived)),
            ("open", true, false, false, Err(Archived)),
            ("open", false, true, false, Err(AdminAdds)),
            // An active member's join changes nothing, whatever admin_adds says.
            ("open", false, true, true, Ok(SelfJoin::AlreadyMember)),
        ];
        for (visibility, archived, admin_adds, active, expected) in cases {
            assert_eq!(
                decide_self_join(visibility, archived, admin_adds, active),
                expected,
                "{visibility} archived={archived} admin_adds={admin_adds} active={active}"
            );
        }
        assert_eq!(
            Private.to_string(),
            "channel is private — request an invitation"
        );
        assert_eq!(Archived.to_string(), "channel is archived");
        assert_eq!(
            AdminAdds.to_string(),
            "only owners and admins can add people to this channel"
        );
    }
}
