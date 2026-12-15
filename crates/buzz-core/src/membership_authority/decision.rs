//! Requests and decisions in a channel with a membership authority
//! (NIP-MA, "Requests" and "Decision").
//!
//! In such a channel a kind:9000, 9001, 9021 or 9022 is stored as a request
//! and applies nothing. The authority answers it with a kind:9023. This
//! module holds the pure rules: which people a request names
//! ([`request_targets`]), whether a kind:9023 is well formed
//! ([`parse_decision`]), and whether it may settle a request given the lists
//! the relay kept ([`check_decision`]). The relay supplies the stored facts
//! and runs the check and the write in one transaction.
//!
//! Where the spec leaves a point open, the answer is a named variant of
//! [`DecisionRejection`] or [`MalformedDecision`] (marked `Spec question`),
//! so a change to the spec is a change to one place.

use std::collections::{BTreeMap, BTreeSet};

use nostr::{Event, EventId};

use crate::channel::MemberRole;
use uuid::Uuid;

use super::is_lower_hex_key;
use crate::kind::{
    KIND_NIP29_JOIN_REQUEST, KIND_NIP29_LEAVE_REQUEST, KIND_NIP29_PUT_USER, KIND_NIP29_REMOVE_USER,
    KIND_NIP29_REQUEST_DECISION,
};

/// The kinds that are stored as requests in a channel with a membership
/// authority.
pub const REQUEST_KINDS: [u32; 4] = [
    KIND_NIP29_PUT_USER,
    KIND_NIP29_REMOVE_USER,
    KIND_NIP29_JOIN_REQUEST,
    KIND_NIP29_LEAVE_REQUEST,
];

/// Most people one kind:9000 or kind:9001 request may name.
pub const MAX_REQUEST_TARGETS: usize = 100;

/// Marker on the `e` tag of a decision that names the request.
pub const REQUEST_MARKER: &str = "request";

/// Marker on the `e` tag of a decision that names the list carrying the
/// approved changes.
pub const LIST_MARKER: &str = "list";

/// Verdict on a `p` tag of a decision.
pub const APPROVED: &str = "approved";

/// Verdict on a `p` tag of a decision.
pub const DECLINED: &str = "declined";

/// A person's 32-byte public key.
pub type Key = [u8; 32];

/// Whether `kind` is stored as a request in a channel with a membership
/// authority.
pub const fn is_request_kind(kind: u32) -> bool {
    matches!(
        kind,
        KIND_NIP29_PUT_USER
            | KIND_NIP29_REMOVE_USER
            | KIND_NIP29_JOIN_REQUEST
            | KIND_NIP29_LEAVE_REQUEST
    )
}

/// Whether approving a request of `kind` says its targets are on the list
/// (put user, join) rather than off it (remove user, leave).
pub const fn request_adds(kind: u32) -> bool {
    matches!(kind, KIND_NIP29_PUT_USER | KIND_NIP29_JOIN_REQUEST)
}

/// Why a request's targets can't be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestRejection {
    /// The event is not a kind:9000, 9001, 9021 or 9022.
    #[error("not a membership request")]
    NotARequest,
    /// A kind:9000 or kind:9001 names nobody.
    #[error("missing p tag")]
    NoTargets,
    /// A `p` tag is not a 32-byte hex key. A request's targets are exactly
    /// the people it names, so one that can't be read refuses the request.
    #[error("p tag must be a 32-byte hex pubkey")]
    BadTarget,
    /// More people than [`MAX_REQUEST_TARGETS`].
    #[error("a request may name at most {MAX_REQUEST_TARGETS} people")]
    TooManyTargets,
    /// A kind:9000 asks for a role that is not a channel role.
    #[error("invalid role: {0}")]
    BadRole(String),
}

/// The people a request names, in tag order without repeats: the author of a
/// kind:9021 or 9022, every `p` of a kind:9000 or 9001. A decision's `p`
/// tags must match this set exactly, and the relay calls this both when it
/// stores a request and when it checks a decision, so the two can't differ.
pub fn request_targets(event: &Event) -> Result<Vec<Key>, RequestRejection> {
    let kind = u32::from(event.kind.as_u16());
    match kind {
        KIND_NIP29_JOIN_REQUEST | KIND_NIP29_LEAVE_REQUEST => Ok(vec![event.pubkey.to_bytes()]),
        KIND_NIP29_PUT_USER | KIND_NIP29_REMOVE_USER => {
            let mut targets: Vec<Key> = Vec::new();
            for tag in event.tags.iter() {
                let parts = tag.as_slice();
                if parts.first().map(String::as_str) != Some("p") {
                    continue;
                }
                let key = parts
                    .get(1)
                    .and_then(|value| hex::decode(value).ok())
                    .and_then(|bytes| Key::try_from(bytes).ok())
                    .ok_or(RequestRejection::BadTarget)?;
                if !targets.contains(&key) {
                    targets.push(key);
                }
                if targets.len() > MAX_REQUEST_TARGETS {
                    return Err(RequestRejection::TooManyTargets);
                }
            }
            if targets.is_empty() {
                return Err(RequestRejection::NoTargets);
            }
            Ok(targets)
        }
        _ => Err(RequestRejection::NotARequest),
    }
}

/// Most people one kind:9000 may name.
pub const MAX_PUT_USER_TARGETS: usize = 100;

/// One person a kind:9000 names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutUserTarget {
    /// The person's 32-byte public key.
    pub pubkey: Vec<u8>,
    /// `None` asks for no role change: an active member keeps their role, and
    /// a new member gets the channel's `join_role`. Defaulting to Member made a
    /// bare self-targeted PUT_USER silently demote an owner.
    pub role: Option<MemberRole>,
}

/// Why a kind:9000's targets can't be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PutUserRejection {
    /// A role is not one of the channel roles.
    #[error("invalid role: {0}")]
    BadRole(String),
    /// A `p` tag is not a 32-byte hex key.
    #[error("p tag must be a 32-byte hex pubkey")]
    BadTarget,
    /// The event names nobody.
    #[error("missing p tag")]
    NoTargets,
    /// More people than [`MAX_PUT_USER_TARGETS`].
    #[error("a put-user may name at most {MAX_PUT_USER_TARGETS} people")]
    TooManyTargets,
}

/// The people a kind:9000 names, in tag order without repeats. As in NIP-29,
/// each `["p", pubkey, role]` may carry its own role; the event's `role` tag
/// is the fallback. A person named twice keeps the first role.
pub fn put_user_targets(event: &Event) -> Result<Vec<PutUserTarget>, PutUserRejection> {
    let parse_role = |value: &str| {
        value
            .parse::<MemberRole>()
            .map_err(|_| PutUserRejection::BadRole(value.to_owned()))
    };
    let event_role = event
        .tags
        .iter()
        .find(|tag| tag.kind().to_string() == "role")
        .and_then(|tag| tag.content())
        .map(parse_role)
        .transpose()?;
    let mut targets: Vec<PutUserTarget> = Vec::new();
    for tag in event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == "p")
    {
        let values = tag.as_slice();
        let pubkey = values
            .get(1)
            .and_then(|value| hex::decode(value).ok())
            .filter(|bytes| bytes.len() == 32)
            .ok_or(PutUserRejection::BadTarget)?;
        let role = match values.get(2).filter(|value| !value.is_empty()) {
            Some(value) => Some(parse_role(value)?),
            None => event_role,
        };
        if !targets.iter().any(|target| target.pubkey == pubkey) {
            targets.push(PutUserTarget { pubkey, role });
        }
    }
    if targets.is_empty() {
        return Err(PutUserRejection::NoTargets);
    }
    if targets.len() > MAX_PUT_USER_TARGETS {
        return Err(PutUserRejection::TooManyTargets);
    }
    Ok(targets)
}

/// What a request asks for: each person it names, in tag order without
/// repeats, and for a kind:9000 the role it asks for them (`None` for the
/// other kinds, which ask for none, and for a kind:9000 that names none).
/// The people are [`request_targets`]' (the signer of a kind:9021 or 9022, the
/// distinct keys of a kind:9001 or 9000) and a kind:9000's roles are
/// [`put_user_targets`]' (the first role a key is given). The relay reads a
/// request by this when it stores it and when it decides whether a request
/// repeats one already pending ([`same_request`]), so the two can't differ.
pub fn request_shape(event: &Event) -> Result<Vec<(Key, Option<MemberRole>)>, RequestRejection> {
    let keys = request_targets(event)?;
    let mut roles: BTreeMap<Key, Option<MemberRole>> = BTreeMap::new();
    if u32::from(event.kind.as_u16()) == KIND_NIP29_PUT_USER {
        let targets = put_user_targets(event).map_err(|error| match error {
            PutUserRejection::BadRole(role) => RequestRejection::BadRole(role),
            PutUserRejection::BadTarget => RequestRejection::BadTarget,
            PutUserRejection::NoTargets => RequestRejection::NoTargets,
            PutUserRejection::TooManyTargets => RequestRejection::TooManyTargets,
        })?;
        for target in targets {
            if let Ok(key) = Key::try_from(target.pubkey) {
                roles.insert(key, target.role);
            }
        }
    }
    Ok(keys
        .into_iter()
        .map(|key| {
            let role = roles.get(&key).copied().flatten();
            (key, role)
        })
        .collect())
}

/// Whether `a` and `b`, two requests of one kind by one signer, ask for the
/// same thing: the same people at the same roles ([`request_shape`]),
/// whatever the order of the tags. A relay hint or a repeated tag changes
/// nothing; another role does. A request that can't be read repeats nothing.
pub fn same_request(a: &Event, b: &Event) -> bool {
    let shape = |event: &Event| -> Option<BTreeSet<(Key, Option<&'static str>)>> {
        Some(
            request_shape(event)
                .ok()?
                .into_iter()
                .map(|(key, role)| (key, role.map(|role| role.as_str())))
                .collect(),
        )
    };
    match (shape(a), shape(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// A verdict on one person a request names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The authority approves the change for this person.
    Approved,
    /// The authority declines it.
    Declined,
}

/// A well-formed kind:9023.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// The channel, from the `h` tag.
    pub channel: Uuid,
    /// The request it settles.
    pub request: EventId,
    /// The list that carries the approved changes. Present exactly when
    /// something is approved.
    pub list: Option<EventId>,
    /// One verdict per person.
    pub verdicts: BTreeMap<Key, Verdict>,
}

impl Decision {
    /// The people the decision approves.
    pub fn approved(&self) -> impl Iterator<Item = &Key> {
        self.verdicts
            .iter()
            .filter(|(_, verdict)| **verdict == Verdict::Approved)
            .map(|(key, _)| key)
    }
}

/// Why a kind:9023 is not well formed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MalformedDecision {
    /// The event is not a kind:9023.
    #[error("not a kind:9023")]
    WrongKind,
    /// The decision needs exactly one `h` tag, `["h", <channel id>]`.
    #[error("decision must have exactly one h tag naming the channel")]
    Channel,
    /// The decision needs exactly one `["e", <id>, "", "request"]`.
    #[error("decision must have exactly one request e tag, [\"e\", <id>, \"\", \"request\"]")]
    Request,
    /// An `e` tag is not `["e", <id>, "", "request"|"list"]`, or there is
    /// more than one `list`. Spec question S2: the spec names only the two
    /// markers and says the list is required when something is approved, so
    /// the relay refuses any other `e` tag and a second `list`.
    #[error("e tags must be [\"e\", <id>, \"\", \"request\" or \"list\"], and at most one list")]
    ListTag,
    /// A `p` tag is not `["p", <lowercase hex key>, "", "approved"|"declined"]`.
    #[error("p tags must be [\"p\", <lowercase hex key>, \"\", \"approved\" or \"declined\"]")]
    VerdictTag,
    /// A person has more than one verdict.
    #[error("decision gives a person more than one verdict")]
    DuplicateVerdict,
    /// The decision gives nobody a verdict.
    #[error("decision gives nobody a verdict")]
    NoVerdicts,
    /// Something is approved but no `list` is cited.
    #[error("a decision that approves anyone must cite the list that carries the change")]
    ApprovalWithoutList,
    /// Spec question S2: the spec says the `list` is omitted when everything
    /// is declined but states no rule for a decision that cites one anyway.
    /// The relay refuses it.
    #[error("a decision that declines everyone must not cite a list")]
    ListWithoutApproval,
}

/// Check the shape of a kind:9023 (decision, "Decision"): the signer, the
/// pending request and the lists are judged by [`check_decision`] and the
/// relay.
pub fn parse_decision(event: &Event) -> Result<Decision, MalformedDecision> {
    if u32::from(event.kind.as_u16()) != KIND_NIP29_REQUEST_DECISION {
        return Err(MalformedDecision::WrongKind);
    }
    let mut channel = None;
    let mut request = None;
    let mut list = None;
    let mut verdicts = BTreeMap::new();
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        match parts.first().map(String::as_str) {
            Some("h") => {
                let [_, value] = parts else {
                    return Err(MalformedDecision::Channel);
                };
                let id = Uuid::parse_str(value).map_err(|_| MalformedDecision::Channel)?;
                if channel.replace(id).is_some() {
                    return Err(MalformedDecision::Channel);
                }
            }
            Some("e") => {
                let [_, id, hint, marker] = parts else {
                    return Err(MalformedDecision::ListTag);
                };
                if !is_lower_hex_key(id) || !hint.is_empty() {
                    return Err(MalformedDecision::ListTag);
                }
                let id = EventId::from_hex(id).map_err(|_| MalformedDecision::ListTag)?;
                match marker.as_str() {
                    REQUEST_MARKER => {
                        if request.replace(id).is_some() {
                            return Err(MalformedDecision::Request);
                        }
                    }
                    LIST_MARKER => {
                        if list.replace(id).is_some() {
                            return Err(MalformedDecision::ListTag);
                        }
                    }
                    _ => return Err(MalformedDecision::ListTag),
                }
            }
            Some("p") => {
                let [_, key, hint, verdict] = parts else {
                    return Err(MalformedDecision::VerdictTag);
                };
                if !is_lower_hex_key(key) || !hint.is_empty() {
                    return Err(MalformedDecision::VerdictTag);
                }
                let verdict = match verdict.as_str() {
                    APPROVED => Verdict::Approved,
                    DECLINED => Verdict::Declined,
                    _ => return Err(MalformedDecision::VerdictTag),
                };
                let key = hex::decode(key)
                    .ok()
                    .and_then(|bytes| Key::try_from(bytes).ok())
                    .ok_or(MalformedDecision::VerdictTag)?;
                if verdicts.insert(key, verdict).is_some() {
                    return Err(MalformedDecision::DuplicateVerdict);
                }
            }
            _ => {}
        }
    }
    let channel = channel.ok_or(MalformedDecision::Channel)?;
    let request = request.ok_or(MalformedDecision::Request)?;
    if verdicts.is_empty() {
        return Err(MalformedDecision::NoVerdicts);
    }
    let approves = verdicts
        .values()
        .any(|verdict| *verdict == Verdict::Approved);
    match (approves, list.is_some()) {
        (true, false) => return Err(MalformedDecision::ApprovalWithoutList),
        (false, true) => return Err(MalformedDecision::ListWithoutApproval),
        _ => {}
    }
    Ok(Decision {
        channel,
        request,
        list,
        verdicts,
    })
}

/// What the relay kept about a list it accepted: where it came in the
/// channel's order of lists and who it names, at any role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListKeys {
    /// The list's position in the channel's order of accepted lists, from 1.
    pub seq: i64,
    /// Everyone the list names.
    pub members: BTreeSet<Key>,
}

impl ListKeys {
    /// Whether this list carries the change a request of `kind` approves for
    /// `key`: an added or joining person is on it at any role, a removed or
    /// leaving person is off it.
    pub fn carries(&self, kind: u32, key: &Key) -> bool {
        self.members.contains(key) == request_adds(kind)
    }
}

/// What the relay stored about the request a decision names.
#[derive(Debug, Clone, Copy)]
pub struct RequestFacts<'a> {
    /// The request's kind.
    pub kind: u32,
    /// The people it names ([`request_targets`] of the stored event).
    pub targets: &'a [Key],
    /// The sequence number of the channel's current list when the request was
    /// stored, or 0 when it had none. Only a list accepted after this can
    /// settle the request.
    pub after_seq: i64,
}

/// Why a well-formed decision can't settle its request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecisionRejection {
    /// The request is not one of the four request kinds.
    #[error("the decision's request is not a membership request")]
    NotARequest,
    /// The `p` tags are not the request's targets exactly.
    #[error("the decision's p tags must name exactly the people the request names")]
    TargetsMismatch,
    /// The cited list is not one the relay accepted for this channel and
    /// still keeps.
    #[error("the cited list is not a list this channel accepted since the request was stored")]
    UnknownList,
    /// The cited list was accepted before the request was stored.
    #[error("the cited list was accepted before the request was stored")]
    ListBeforeRequest,
    /// The cited list does not carry an approved change.
    #[error("the cited list does not carry the approved change for {0}")]
    CitedListLacksChange(String),
    /// The current list does not carry an approved change: someone was
    /// removed or re-added since, so an approval can't land.
    #[error("the channel's current list does not carry the approved change for {0}")]
    CurrentListLacksChange(String),
}

/// Whether `decision` may settle `request`, given the cited list (`None`
/// when the relay has no such list) and the channel's current list. The rules
/// are the spec's "Decision": the `p` tags match the targets exactly; when
/// anything is approved the cited list was accepted after the request was
/// stored, and both it and the current list carry every approved change.
/// Roles are never compared: approving a kind:9000 says only that the person
/// is still on the list.
pub fn check_decision(
    decision: &Decision,
    request: &RequestFacts<'_>,
    cited: Option<&ListKeys>,
    current: Option<&ListKeys>,
) -> Result<(), DecisionRejection> {
    if !is_request_kind(request.kind) {
        return Err(DecisionRejection::NotARequest);
    }
    let named: BTreeSet<&Key> = decision.verdicts.keys().collect();
    let targets: BTreeSet<&Key> = request.targets.iter().collect();
    if named != targets {
        return Err(DecisionRejection::TargetsMismatch);
    }
    if decision.approved().next().is_none() {
        return Ok(());
    }
    let cited = cited.ok_or(DecisionRejection::UnknownList)?;
    if cited.seq <= request.after_seq {
        return Err(DecisionRejection::ListBeforeRequest);
    }
    let current = current.ok_or(DecisionRejection::UnknownList)?;
    for key in decision.approved() {
        if !cited.carries(request.kind, key) {
            return Err(DecisionRejection::CitedListLacksChange(hex::encode(key)));
        }
        if !current.carries(request.kind, key) {
            return Err(DecisionRejection::CurrentListLacksChange(hex::encode(key)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    const CHANNEL: &str = "6f1c1f8e-3c2a-4b6e-9d43-2a7c5e8b9f10";

    fn key() -> String {
        Keys::generate().public_key().to_hex()
    }

    fn id(byte: char) -> String {
        byte.to_string().repeat(64)
    }

    fn event(kind: u32, tags: &[Vec<&str>]) -> Event {
        EventBuilder::new(Kind::Custom(kind as u16), "")
            .tags(
                tags.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .sign_with_keys(&Keys::generate())
            .expect("sign")
    }

    fn decision(tags: &[Vec<&str>]) -> Result<Decision, MalformedDecision> {
        parse_decision(&event(KIND_NIP29_REQUEST_DECISION, tags))
    }

    fn keys(set: &[Key]) -> BTreeSet<Key> {
        set.iter().copied().collect()
    }

    fn bytes(hex_key: &str) -> Key {
        Key::try_from(hex::decode(hex_key).expect("hex")).expect("32 bytes")
    }

    /// 9021 and 9022 name their author; 9000 and 9001 name every `p`, once.
    /// Mutation: take only the first `p`, or keep repeats → RED.
    #[test]
    fn a_request_names_exactly_the_people_in_it() {
        let (a, b) = (key(), key());
        let put = event(
            9000,
            &[
                vec!["h", CHANNEL],
                vec!["p", &a],
                vec!["p", &b, "admin"],
                vec!["p", &a],
            ],
        );
        assert_eq!(request_targets(&put), Ok(vec![bytes(&a), bytes(&b)]));
        let remove = event(9001, &[vec!["p", &b]]);
        assert_eq!(request_targets(&remove), Ok(vec![bytes(&b)]));
        for kind in [9021, 9022] {
            let own = event(kind, &[vec!["h", CHANNEL], vec!["p", &a]]);
            assert_eq!(request_targets(&own), Ok(vec![own.pubkey.to_bytes()]));
        }
    }

    /// A target that can't be read refuses the request instead of dropping
    /// out of it, nobody is no request, and 100 is the most.
    /// Mutation: skip a malformed `p`, or drop either bound → RED.
    #[test]
    fn a_request_with_an_unreadable_or_missing_target_is_refused() {
        let a = key();
        for kind in [9000, 9001] {
            assert_eq!(
                request_targets(&event(kind, &[vec!["p", &a], vec!["p", "nonsense"]])),
                Err(RequestRejection::BadTarget)
            );
            assert_eq!(
                request_targets(&event(kind, &[vec!["p", &a[..62]]])),
                Err(RequestRejection::BadTarget)
            );
            assert_eq!(
                request_targets(&event(kind, &[vec!["h", CHANNEL]])),
                Err(RequestRejection::NoTargets)
            );
        }
        let many: Vec<String> = (0..=MAX_REQUEST_TARGETS).map(|_| key()).collect();
        let tags: Vec<Vec<&str>> = many.iter().map(|k| vec!["p", k.as_str()]).collect();
        assert_eq!(
            request_targets(&event(9000, &tags)),
            Err(RequestRejection::TooManyTargets)
        );
        assert!(request_targets(&event(9000, &tags[1..])).is_ok());
        assert_eq!(
            request_targets(&event(9002, &[vec!["p", &a]])),
            Err(RequestRejection::NotARequest)
        );
    }

    fn event_by(signer: &Keys, kind: u32, tags: &[Vec<&str>]) -> Event {
        EventBuilder::new(Kind::Custom(kind as u16), "")
            .tags(
                tags.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .sign_with_keys(signer)
            .expect("sign")
    }

    /// A request is read by the people it names and, for a kind:9000, the first
    /// role each is given; a retry is the same request when that reading is
    /// the same, whatever the hint, order or repeats, and another when the
    /// people or a kind:9000's role differ. A role that can't be parsed refuses
    /// the request.
    /// Mutation: compare the raw tags, read a role off a kind:9001, take the
    /// last role of a key instead of the first, or skip the role of a kind:9000
    /// → RED.
    #[test]
    fn a_retry_is_the_same_request_when_it_names_the_same_people_at_the_same_roles() {
        let (a, b) = (key(), key());
        let signer = Keys::generate();
        let same = |kind: u32, first: &[Vec<&str>], second: &[Vec<&str>]| {
            same_request(
                &event_by(&signer, kind, first),
                &event_by(&signer, kind, second),
            )
        };
        let hint = "wss://relay.example";
        // A kind:9001: its third element is a relay hint, not a role.
        let removal = [vec!["p", &a], vec!["p", &b]];
        assert!(same(9001, &removal, &[vec!["p", &a, hint], vec!["p", &b]]));
        assert!(same(
            9001,
            &removal,
            &[vec!["p", &b], vec!["p", &a], vec!["p", &a, "x"]]
        ));
        assert!(!same(9001, &removal, &[vec!["p", &a]]));
        // A kind:9021 or 9022 is its signer's, whatever it carries.
        for kind in [9021, 9022] {
            assert!(same(kind, &[], &[vec!["p", &a, hint]]));
            assert!(same(kind, &[vec!["p", &b]], &[vec!["p", &a]]));
        }
        // A kind:9000: the first role of a key, from its tag or the event's.
        assert!(same(
            9000,
            &[vec!["p", &a, "member"]],
            &[vec!["p", &a], vec!["role", "member"]]
        ));
        assert!(same(
            9000,
            &[vec!["p", &a, "member"]],
            &[vec!["p", &a, "member"], vec!["p", &a, "admin"]]
        ));
        assert!(!same(
            9000,
            &[vec!["p", &a, "member"]],
            &[vec!["p", &a, "admin"]]
        ));
        assert!(!same(9000, &[vec!["p", &a, "member"]], &[vec!["p", &a]]));
        assert!(!same(
            9000,
            &[vec!["p", &a, "member"]],
            &[vec!["p", &a, "admin"], vec!["p", &a, "member"]]
        ));
        // A role that is none refuses the request, and so repeats nothing.
        assert_eq!(
            request_shape(&event_by(&signer, 9000, &[vec!["p", &a, "emperor"]])),
            Err(RequestRejection::BadRole("emperor".into()))
        );
        assert!(!same(
            9000,
            &[vec!["p", &a, "emperor"]],
            &[vec!["p", &a, "emperor"]]
        ));
    }

    fn well_formed(approved: &str, declined: &str) -> Vec<Vec<String>> {
        vec![
            vec!["h".into(), CHANNEL.into()],
            vec!["e".into(), id('a'), String::new(), "request".into()],
            vec!["e".into(), id('b'), String::new(), "list".into()],
            vec![
                "p".into(),
                approved.into(),
                String::new(),
                "approved".into(),
            ],
            vec![
                "p".into(),
                declined.into(),
                String::new(),
                "declined".into(),
            ],
        ]
    }

    fn refs(tags: &[Vec<String>]) -> Vec<Vec<&str>> {
        tags.iter()
            .map(|tag| tag.iter().map(String::as_str).collect())
            .collect()
    }

    #[test]
    fn a_well_formed_decision_parses() {
        let (a, d) = (key(), key());
        let tags = well_formed(&a, &d);
        let parsed = decision(&refs(&tags)).expect("well formed");
        assert_eq!(parsed.channel, CHANNEL.parse::<Uuid>().expect("uuid"));
        assert_eq!(parsed.request, EventId::from_hex(&id('a')).expect("id"));
        assert_eq!(parsed.list, Some(EventId::from_hex(&id('b')).expect("id")));
        assert_eq!(
            parsed.approved().copied().collect::<Vec<_>>(),
            vec![bytes(&a)]
        );
        assert_eq!(parsed.verdicts.get(&bytes(&d)), Some(&Verdict::Declined));
        // Tags the NIP doesn't name are ignored.
        let mut extra = tags;
        extra.push(vec!["alt".into(), "decision".into()]);
        assert!(decision(&refs(&extra)).is_ok());
    }

    /// Every shape rule has a case. Mutation: drop any one check in
    /// `parse_decision` → its row goes RED.
    #[test]
    fn a_malformed_decision_is_refused() {
        let (a, d) = (key(), key());
        let ok = well_formed(&a, &d);
        let cases: Vec<(&str, Vec<Vec<String>>, MalformedDecision)> = vec![
            ("no h", ok[1..].to_vec(), MalformedDecision::Channel),
            (
                "two h",
                [ok.clone(), vec![ok[0].clone()]].concat(),
                MalformedDecision::Channel,
            ),
            (
                "h not a uuid",
                [vec![vec!["h".into(), "x".into()]], ok[1..].to_vec()].concat(),
                MalformedDecision::Channel,
            ),
            (
                "no request",
                [ok[..1].to_vec(), ok[2..].to_vec()].concat(),
                MalformedDecision::Request,
            ),
            (
                "two requests",
                [ok.clone(), vec![ok[1].clone()]].concat(),
                MalformedDecision::Request,
            ),
            (
                "two lists",
                [ok.clone(), vec![ok[2].clone()]].concat(),
                MalformedDecision::ListTag,
            ),
            (
                "unmarked e",
                [ok.clone(), vec![vec!["e".into(), id('c')]]].concat(),
                MalformedDecision::ListTag,
            ),
            (
                "unknown marker",
                [
                    ok.clone(),
                    vec![vec!["e".into(), id('c'), String::new(), "root".into()]],
                ]
                .concat(),
                MalformedDecision::ListTag,
            ),
            (
                "relay hint on e",
                [
                    ok[..2].to_vec(),
                    vec![vec!["e".into(), id('b'), "wss://x".into(), "list".into()]],
                    ok[3..].to_vec(),
                ]
                .concat(),
                MalformedDecision::ListTag,
            ),
            (
                "p without the hint slot",
                [
                    ok[..4].to_vec(),
                    vec![vec!["p".into(), d.clone(), "declined".into()]],
                ]
                .concat(),
                MalformedDecision::VerdictTag,
            ),
            (
                "unknown verdict",
                [
                    ok[..4].to_vec(),
                    vec![vec!["p".into(), d.clone(), String::new(), "maybe".into()]],
                ]
                .concat(),
                MalformedDecision::VerdictTag,
            ),
            (
                "uppercase key",
                [
                    ok[..4].to_vec(),
                    vec![vec![
                        "p".into(),
                        d.to_uppercase(),
                        String::new(),
                        "declined".into(),
                    ]],
                ]
                .concat(),
                MalformedDecision::VerdictTag,
            ),
            (
                "a person twice",
                [
                    ok.clone(),
                    vec![vec![
                        "p".into(),
                        a.clone(),
                        String::new(),
                        "declined".into(),
                    ]],
                ]
                .concat(),
                MalformedDecision::DuplicateVerdict,
            ),
            ("nobody", ok[..3].to_vec(), MalformedDecision::NoVerdicts),
            (
                "approval without a list",
                [ok[..2].to_vec(), ok[3..].to_vec()].concat(),
                MalformedDecision::ApprovalWithoutList,
            ),
            (
                "list with every person declined",
                [
                    ok[..3].to_vec(),
                    vec![vec![
                        "p".into(),
                        d.clone(),
                        String::new(),
                        "declined".into(),
                    ]],
                ]
                .concat(),
                MalformedDecision::ListWithoutApproval,
            ),
        ];
        for (name, tags, expected) in cases {
            assert_eq!(decision(&refs(&tags)), Err(expected), "{name}");
        }
        assert_eq!(
            parse_decision(&event(9000, &[vec!["h", CHANNEL]])),
            Err(MalformedDecision::WrongKind)
        );
    }

    /// An all-declined decision has no list at all.
    #[test]
    fn declining_everyone_needs_no_list() {
        let d = key();
        let parsed = decision(&[
            vec!["h", CHANNEL],
            vec!["e", &id('a'), "", "request"],
            vec!["p", &d, "", "declined"],
        ])
        .expect("decline");
        assert_eq!(parsed.list, None);
    }

    fn put(targets: &[Key], approved: &[Key], list: bool) -> (Decision, Vec<Key>) {
        let verdicts = targets
            .iter()
            .map(|t| {
                (
                    *t,
                    if approved.contains(t) {
                        Verdict::Approved
                    } else {
                        Verdict::Declined
                    },
                )
            })
            .collect();
        (
            Decision {
                channel: CHANNEL.parse().expect("uuid"),
                request: EventId::from_hex(&id('a')).expect("id"),
                list: list.then(|| EventId::from_hex(&id('b')).expect("id")),
                verdicts,
            },
            targets.to_vec(),
        )
    }

    fn list(seq: i64, members: &[Key]) -> ListKeys {
        ListKeys {
            seq,
            members: keys(members),
        }
    }

    /// An approved add needs the person on the cited list and on the current
    /// one, at any role; an approved remove needs them off both.
    /// Mutations: check only the cited list, only the current list, or
    /// invert `request_adds` → a row goes RED.
    #[test]
    fn an_approval_needs_both_lists_to_carry_the_change() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        for (kind, on, off) in [
            (9000, true, false),
            (9021, true, false),
            (9001, false, true),
            (9022, false, true),
        ] {
            let carrying = |present: bool| {
                let members: Vec<Key> = if present { vec![a, b] } else { vec![b] };
                list(2, &members)
            };
            let (decision, targets) = put(&[a], &[a], true);
            let facts = RequestFacts {
                kind,
                targets: &targets,
                after_seq: 1,
            };
            let good = carrying(on);
            let bad = carrying(off);
            assert_eq!(
                check_decision(&decision, &facts, Some(&good), Some(&good)),
                Ok(())
            );
            assert!(matches!(
                check_decision(&decision, &facts, Some(&bad), Some(&good)),
                Err(DecisionRejection::CitedListLacksChange(_))
            ));
            assert!(matches!(
                check_decision(&decision, &facts, Some(&good), Some(&bad)),
                Err(DecisionRejection::CurrentListLacksChange(_))
            ));
        }
    }

    /// Only a list accepted after the request was stored can settle it, and
    /// the cited list must be one the relay kept.
    /// Mutation: `<` for `<=` on `after_seq`, or accept a missing list → RED.
    #[test]
    fn the_cited_list_must_come_after_the_request() {
        let a = [1u8; 32];
        let (decision, targets) = put(&[a], &[a], true);
        let facts = RequestFacts {
            kind: 9021,
            targets: &targets,
            after_seq: 3,
        };
        let on = |seq| list(seq, &[a]);
        assert_eq!(
            check_decision(&decision, &facts, Some(&on(3)), Some(&on(4))),
            Err(DecisionRejection::ListBeforeRequest)
        );
        assert_eq!(
            check_decision(&decision, &facts, Some(&on(2)), Some(&on(4))),
            Err(DecisionRejection::ListBeforeRequest)
        );
        assert_eq!(
            check_decision(&decision, &facts, Some(&on(4)), Some(&on(4))),
            Ok(())
        );
        // A renewal after the approving list does not break the decision.
        assert_eq!(
            check_decision(&decision, &facts, Some(&on(4)), Some(&on(6))),
            Ok(())
        );
        assert_eq!(
            check_decision(&decision, &facts, None, Some(&on(4))),
            Err(DecisionRejection::UnknownList)
        );
        assert_eq!(
            check_decision(&decision, &facts, Some(&on(4)), None),
            Err(DecisionRejection::UnknownList)
        );
    }

    /// The `p` tags are the targets exactly: none missing, none extra.
    /// Mutation: compare subsets in either direction → RED.
    #[test]
    fn the_decision_names_exactly_the_requests_targets() {
        let (a, b, c) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let facts_targets = [a, b];
        let facts = RequestFacts {
            kind: 9000,
            targets: &facts_targets,
            after_seq: 0,
        };
        let both = list(1, &[a, b]);
        let (full, _) = put(&[a, b], &[a, b], true);
        assert_eq!(
            check_decision(&full, &facts, Some(&both), Some(&both)),
            Ok(())
        );
        let (short, _) = put(&[a], &[a], true);
        let (extra, _) = put(&[a, b, c], &[a], true);
        let (swapped, _) = put(&[a, c], &[a], true);
        for decision in [short, extra, swapped] {
            assert_eq!(
                check_decision(&decision, &facts, Some(&both), Some(&both)),
                Err(DecisionRejection::TargetsMismatch)
            );
        }
        // A mixed answer settles the whole request, and a decline needs no list.
        let (mixed, _) = put(&[a, b], &[a], true);
        let only_a = list(1, &[a]);
        assert_eq!(
            check_decision(&mixed, &facts, Some(&only_a), Some(&only_a)),
            Ok(())
        );
        let (declined, _) = put(&[a, b], &[], false);
        assert_eq!(check_decision(&declined, &facts, None, None), Ok(()));
        let not_a_request = RequestFacts {
            kind: 9002,
            targets: &facts_targets,
            after_seq: 0,
        };
        assert_eq!(
            check_decision(&declined, &not_a_request, None, None),
            Err(DecisionRejection::NotARequest)
        );
    }
}
