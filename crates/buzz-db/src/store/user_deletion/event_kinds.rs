//! The one place that says which user-deletion stage handles each event kind.
//!
//! `purge_content` and `purge_account` delete the kinds they own here.
//! `purge_profile` removes the profile only after rerunning those two stages'
//! own selectors and finding nothing left, so the three stages cannot disagree
//! about a kind. Every registered kind (`buzz_core::kind::ALL_KINDS`) must be
//! classified below; the unit test fails the build on an unclassified kind.

/// Kinds `purge_content` selects from the target's authored events.
pub const CONTENT: &[i32] = &[
    5, 41010, 41011, 41012, 46020, 46030, 46031, 3, 10000, 10001, 10002, 10003, 30000, 30003,
    30315, 30078, 30300, 30174, 44200, 43001, 43002, 43003, 43004, 43005, 43006, 30620, 30350, 1,
    7, 9, 30023, 40001, 40002, 40003, 40004, 40005, 40006, 40007, 40008, 45001, 45002, 45003,
    // Signer-owned definitions, including shared publications. Project membership
    // grants no ownership over its repositories; their events remain excluded.
    // Kind 30181 role grants go with their owner. Deleting only the agent leaves
    // them stored. The owner can still retire them (NIP-OA, Lifecycle).
    30175, 30176, 30178, 30030, 30180, 30181, 30621,
    // Private per-viewer state: only the trusted relay's matching d/p snapshot.
    30622, 1063,
    // NIP-PM pin and unpin commands. A recent one keeps its ID and timestamp
    // (`crate::pins::keeps_replay_record`).
    40010, 40011,
    // Schedule instructions. The relay-signed statuses are selected through
    // the schedule rows (`owned::plan`).
    30360,
    // NIP-29 channel create, join and leave commands. The relay applies them
    // to `channels` and `channel_members` on ingest; nothing reads the stored
    // event afterwards, so removing it leaves the channel in place.
    9007, 9021, 9022,
];

/// A `channel_members` selector narrowed to channels without a membership
/// authority (NIP-MA). Account deletion leaves the rows of a channel with an
/// authority in place, because only the authority's list changes who is in
/// it: the deleted key stays on the list until the authority drops it. Every
/// stage that decides whether membership rows remain uses this text, so
/// cleanup can finish without them.
macro_rules! account_memberships {
    ($selector:literal) => {
        concat!(
            $selector,
            " AND NOT EXISTS (SELECT 1 FROM channels authority_channel \
             WHERE authority_channel.community_id=channel_members.community_id \
             AND authority_channel.id=channel_members.channel_id \
             AND authority_channel.membership_authority IS NOT NULL)"
        )
    };
}

/// The predicate, over an `authored` row aliased `$alias`, that selects the
/// events `purge_content` deletes: its kinds (`$4` is [`CONTENT`]), and a
/// kind:9000 or 9001 that is a NIP-MA membership request, meaning its id is in
/// `membership_authority_request_events`, which a withdrawal, a takedown and the
/// erasure of the request's own row leave in place. Those two kinds are not content kinds
/// (they stay in [`NOT_DELETED`], since they can be stored outside NIP-MA, as
/// channel commands), so only the request rows select them. The content
/// stage, its excluded-kind report and profile cleanup's rerun all use exactly
/// this text, so the three cannot disagree about a request.
macro_rules! content_selected {
    ($alias:literal) => {
        concat!(
            "(",
            $alias,
            ".kind=ANY($4) OR (",
            $alias,
            ".kind IN (9000,9001) AND EXISTS (SELECT 1 FROM membership_authority_request_events request \
             WHERE request.community_id=",
            $alias,
            ".community_id AND request.request_id=",
            $alias,
            ".id)))"
        )
    };
}

/// SQL list of the personal-state kinds `purge_account` deletes.
macro_rules! account_personal_kinds {
    () => {
        "3,10000,10001,10002,10003,10030,30000,30003,30315,30078"
    };
}

/// `purge_account`'s selector for the human's personal-state events. Profile
/// cleanup reruns it, so both stages use exactly this text.
macro_rules! personal_events {
    () => {
        concat!(
            "pubkey=decode($2,'hex') AND kind IN (",
            account_personal_kinds!(),
            ")"
        )
    };
}

/// SQL list of the kinds `purge_profile` inspects as profile records.
macro_rules! profile_kinds {
    () => {
        "0,10100,30177,30179,30382,9035,9036,8002,8003,13535"
    };
}

/// Kinds in [`account_personal_kinds!`]: only directly authored personal state.
pub const ACCOUNT: &[i32] =
    &parse::<{ count(account_personal_kinds!()) }>(account_personal_kinds!());

/// Kinds in [`profile_kinds!`]; profile cleanup checks signer and subject per kind.
pub const PROFILE: &[i32] = &parse::<{ count(profile_kinds!()) }>(profile_kinds!());

/// Number of entries in a comma-separated SQL kind list.
const fn count(list: &str) -> usize {
    let bytes = list.as_bytes();
    let (mut i, mut n) = (0, 1);
    while i < bytes.len() {
        if bytes[i] == b',' {
            n += 1;
        }
        i += 1;
    }
    n
}

/// Parse a comma-separated SQL kind list at compile time, so the SQL text and
/// the Rust slice come from one declaration. A malformed list fails the build.
const fn parse<const N: usize>(list: &str) -> [i32; N] {
    let bytes = list.as_bytes();
    let mut kinds = [0; N];
    let (mut i, mut k, mut digits) = (0, 0, 0);
    while i <= bytes.len() {
        if i == bytes.len() || bytes[i] == b',' {
            assert!(digits > 0, "empty kind in SQL list");
            k += 1;
            digits = 0;
        } else {
            assert!(
                bytes[i].is_ascii_digit(),
                "SQL kind list must be digits and commas"
            );
            kinds[k] = kinds[k] * 10 + (bytes[i] - b'0') as i32;
            digits += 1;
        }
        i += 1;
    }
    kinds
}

/// Shared records that deliberately survive a member's deletion: repository
/// announcements and state (30617/30618) and canvas revisions (40100).
pub const RETAINED: &[i32] = &[30617, 30618, 40100];

/// Kinds users can publish and the relay stores, but no stage deletes yet.
/// They survive deletion and do not block it. Moving one into a stage is a
/// product decision; listing it here keeps that gap visible. The one
/// exception is a kind:9000 or 9001 that is a NIP-MA membership request:
/// `purge_content` removes it through its `membership_authority_request_events`
/// row ([`content_selected!`]), and any other 9000 or 9001 stays.
pub const NOT_DELETED: &[i32] = &[
    // Repository governance and NIP-34 patches, pull requests, issues, statuses.
    9060, 9061, 9062, 1617, 1618, 1619, 1621, 1630, 1631, 1632, 1633,
    // Channel administration and moderation commands, and a membership
    // authority's decision on a request (9023).
    9000, 9001, 9002, 9005, 9008, 9023, 9050, 9040, 9041, 9042, 9043, 9044,
    // Huddle lifecycle and guidelines.
    48100, 48101, 48102, 48103, 48106,
    // Community administration commands: membership, roles, workspace profile and grants.
    9030, 9031, 9032, 9033, 9034,
    // Artifacts, and NIP-59 gift wraps (signed by a one-time key, not the user).
    45010, 1059,
];

/// Kinds users can publish that are kept outside `events`: reports go to
/// `moderation_reports`, and product feedback to `product_feedback`, which
/// account cleanup deletes.
pub const STORED_ELSEWHERE: &[i32] = &[1984, 42000];

/// Signed management commands accepted only by their dedicated endpoint.
/// Community trust and expiring replay receipts live outside `events`.
pub const MANAGEMENT_ONLY: &[i32] = &[9037, 9038];

/// Ephemeral kinds (NIP-01: 20000–29999). The relay never stores them.
pub const NOT_STORED: &[i32] = &[
    20001, 20002, 20003, 22242, 24134, 24200, 24242, 24243, 24245, 24260, 24810, 27235, 27236,
    28936,
];

/// Unregistered kinds that old data can still hold. Content deletes them.
pub const LEGACY: &[i32] = &[
    // The V1 stream message kind, before kind 9.
    40001,
];

/// Kinds only the relay signs; the relay rejects them from users.
pub const RELAY_SIGNED: &[i32] = &[
    41, 8000, 8001, 9009, 13534, 30361, 30623, 39000, 39001, 39002, 39003, 39005, 39006, 39007,
    39008, 39009, 39010, 39012, 40099, 40901, 40902, 41001, 44100, 44101, 45011, 46001, 46002,
    46003, 46004, 46005, 46006, 46007, 46010, 46011, 46012, 48001, 48104, 49001,
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn set(kinds: &[i32]) -> BTreeSet<i32> {
        let set: BTreeSet<i32> = kinds.iter().copied().collect();
        assert_eq!(set.len(), kinds.len(), "duplicate kind in {kinds:?}");
        set
    }

    #[test]
    fn sql_lists_match_their_constants() {
        assert_eq!(
            set(ACCOUNT),
            set(&[3, 10000, 10001, 10002, 10003, 10030, 30000, 30003, 30315, 30078])
        );
        assert_eq!(
            set(PROFILE),
            set(&[0, 10100, 30177, 30179, 30382, 9035, 9036, 8002, 8003, 13535])
        );
        assert_eq!(
            personal_events!(),
            "pubkey=decode($2,'hex') AND kind IN (3,10000,10001,10002,10003,10030,30000,30003,30315,30078)"
        );
    }

    #[test]
    fn every_registered_kind_is_classified_once() {
        let deleted: BTreeSet<i32> = set(CONTENT)
            .union(&set(ACCOUNT))
            .chain(set(PROFILE).iter())
            .copied()
            .collect();
        let others = [
            ("RETAINED", RETAINED),
            ("NOT_DELETED", NOT_DELETED),
            ("STORED_ELSEWHERE", STORED_ELSEWHERE),
            ("MANAGEMENT_ONLY", MANAGEMENT_ONLY),
            ("NOT_STORED", NOT_STORED),
            ("RELAY_SIGNED", RELAY_SIGNED),
        ];
        let mut classified = deleted.clone();
        for (name, kinds) in others {
            for kind in set(kinds) {
                assert!(
                    classified.insert(kind),
                    "kind {kind} in {name} is also classified elsewhere"
                );
            }
        }
        for &kind in NOT_STORED {
            assert!(
                (20000..30000).contains(&kind),
                "kind {kind} is not ephemeral"
            );
        }
        let registered: BTreeSet<i32> = buzz_core::kind::ALL_KINDS
            .iter()
            .map(|&kind| i32::try_from(kind).unwrap())
            .collect();
        let missing: Vec<_> = registered.difference(&classified).collect();
        assert!(
            missing.is_empty(),
            "kinds {missing:?} are not classified for user deletion; add each to a list in \
             user_deletion/event_kinds.rs"
        );
        let stale: Vec<_> = classified
            .difference(&registered)
            .filter(|kind| !LEGACY.contains(kind))
            .collect();
        assert!(
            stale.is_empty(),
            "kinds {stale:?} are classified for user deletion but missing from ALL_KINDS"
        );
    }
}
