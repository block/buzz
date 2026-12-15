//! NIP-MA membership authority: reading an authority-signed member list.
//!
//! A channel with a membership authority has one key that signs its
//! kind:39002 member list. This module holds the reader algorithm from
//! `docs/nips/NIP-MA.md`: the well-formed check, NIP-01 ordering, the
//! future-skew rule, `valid_until` and changing authorities. It is pure:
//! callers supply the clock.
//!
//! The relay's accept rule for an authority list is
//! [`accept`](crate::membership_authority::accept) with a fully known
//! [`ListPin`](crate::membership_authority::ListPin), so the relay and any
//! other reader judge a list from the same bytes the same way. The list it
//! returns says, in its `next_authority`, whether the authority changes.
//!
//! A reader outside the relay holds a pin that moves when the authority
//! changes, and may be pinned to the channel's creator instead of an
//! authority. [`Reader`](crate::membership_authority::Reader) holds that
//! state and applies reader algorithm steps 0 to 4 to each list it sees;
//! its `observe` also verifies the event's id and signature.
//!
//! [`decision`] holds the rules for requests and the authority's kind:9023
//! decisions on them.

pub mod decision;

use std::cmp::Ordering;
use std::collections::BTreeMap;

use nostr::{Event, EventId, PublicKey};
use uuid::Uuid;

use crate::channel::{ChannelType, MemberRole};
use crate::kind::KIND_NIP29_GROUP_MEMBERS;

/// Tag naming a channel's membership authority, on kind:9007 and kind:39000.
pub const MEMBERSHIP_AUTHORITY_TAG: &str = "membership_authority";

/// Tag carrying the channel's community UUID, on kind:39000 and kind:39002.
pub const COMMUNITY_TAG: &str = "community";

/// Tag carrying the Unix second until which an off-relay reader may rely on
/// a list.
pub const VALID_UNTIL_TAG: &str = "valid_until";

/// Why the relay refuses to change the membership of a channel with a
/// membership authority by any route but the authority's own list. The relay
/// prefixes it with `restricted: ` when it answers a client.
pub const MEMBERSHIP_SET_BY_AUTHORITY: &str =
    "membership in this channel is set by its membership authority";

/// How far ahead of the reader's clock a list may be dated, in seconds.
/// A list dated later is set aside and checked again later.
pub const MAX_FUTURE_SKEW_SECS: u64 = 10 * 60;

/// NIP-11 `supported_extensions` entry for a relay that supports NIP-MA.
pub const NIP11_EXTENSION: &str = "buzz-membership-authority";

/// What a reader knows about a list from somewhere the relay doesn't
/// control. `channel_type` and `creator` are optional for readers; when
/// set, the list's `t` and `P` must equal them. The relay always sets both.
#[derive(Debug, Clone, Copy)]
pub struct ListPin<'a> {
    /// The authority's key.
    pub authority: &'a PublicKey,
    /// The channel id: the list's `d` tag.
    pub channel_id: &'a str,
    /// The channel's community. The list's `community` tag must be this UUID
    /// in lowercase, hyphenated form.
    pub community: &'a Uuid,
    /// The channel type, when known.
    pub channel_type: Option<ChannelType>,
    /// The channel creator's key, when known.
    pub creator: Option<&'a PublicKey>,
}

impl<'a> ListPin<'a> {
    /// The pin without its authority, for a [`Reader`], which tracks the
    /// authority itself.
    pub fn channel(&self) -> ChannelPin<'a> {
        ChannelPin {
            channel_id: self.channel_id,
            community: self.community,
            channel_type: self.channel_type,
            creator: self.creator,
        }
    }
}

/// What a [`Reader`] knows about the channel from somewhere the relay
/// doesn't control. Its authority is not here: a reader's authority moves
/// as the channel changes hands.
#[derive(Debug, Clone, Copy)]
pub struct ChannelPin<'a> {
    /// The channel id: the list's `d` tag.
    pub channel_id: &'a str,
    /// The channel's community, as for [`ListPin::community`].
    pub community: &'a Uuid,
    /// The channel type, when known.
    pub channel_type: Option<ChannelType>,
    /// The channel creator's key, when known. A reader pinned to the
    /// creator checks `P` against that pin instead.
    pub creator: Option<&'a PublicKey>,
}

/// Why a kind:39002 is not a well-formed authority list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MalformedList {
    /// The event is not a kind:39002.
    #[error("not a kind:39002")]
    WrongKind,
    /// The event is not signed by the pinned authority.
    #[error("not signed by the channel's membership authority")]
    WrongSigner,
    /// The event's id or signature doesn't verify.
    #[error("invalid event id or signature")]
    BadSignature,
    /// The list needs exactly one `d` tag equal to the channel id.
    #[error("list must have exactly one d tag naming the channel")]
    Channel,
    /// The list needs exactly one `community` tag equal to the community.
    #[error("list must have exactly one community tag naming the channel's community")]
    Community,
    /// The list needs exactly one `t` tag holding `stream`, `forum` or
    /// `group`, equal to the channel type when that is known.
    #[error("list must have exactly one t tag holding the channel type")]
    ChannelType,
    /// The list needs exactly one `P` tag holding a lowercase hex key,
    /// equal to the creator when that is known.
    #[error("list must have exactly one P tag holding the channel creator")]
    Creator,
    /// The list has more than one `valid_until`, or one that is not a
    /// decimal integer without sign or leading zeros, at most 2^63−1.
    #[error("list may have at most one valid_until holding a decimal integer up to 2^63-1")]
    ValidUntil,
    /// The list has more than one `membership_authority` tag, or one that is
    /// not `[name, <lowercase hex key or "none">]`.
    #[error(
        "list may have at most one membership_authority tag holding a lowercase hex key or none"
    )]
    NextAuthority,
    /// A `p` tag is not `["p", <lowercase hex key>, "", <role>]`.
    #[error("member tags must be [\"p\", <lowercase hex key>, \"\", <role>]")]
    MemberTag,
    /// A key appears in more than one `p` tag.
    #[error("list names a member more than once")]
    DuplicateMember,
    /// No `p` tag has the `owner` role.
    #[error("list names no owner")]
    NoOwner,
}

/// A list's position in NIP-01 ordering: all the accept rule and the
/// reader need to remember about the newest list they hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListHead {
    /// The list event's `created_at`, in Unix seconds.
    pub created_at: u64,
    /// The list event's id.
    pub id: EventId,
}

impl ListHead {
    /// Whether this list comes after `other` by NIP-01's ordering: a later
    /// `created_at`, or the same `created_at` and a lower id.
    pub fn is_newer_than(&self, other: &ListHead) -> bool {
        match self.created_at.cmp(&other.created_at) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => self.id.as_bytes() < other.id.as_bytes(),
        }
    }
}

/// The authority a list hands the channel to: its `membership_authority`
/// tag (see "Changing authorities" in the NIP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextAuthority {
    /// From this list on, this key (lowercase hex) signs the channel's
    /// lists. A key equal to the current authority changes nothing.
    Key(String),
    /// The tag value `none`: the channel goes back to the relay, and no
    /// authority list for it counts after this one.
    Relay,
}

/// What a list says about the channel's authority, from its
/// `membership_authority` tag alone (the one reading the relay and a client
/// both use, so they cannot differ): no tag leaves the authority as it is, a
/// key hands the channel to that key (a key equal to the signer changes
/// nothing), and `none` gives it back to the relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListedAuthority {
    /// The list carries no `membership_authority` tag.
    Unchanged,
    /// The list names this key (lowercase hex).
    Key(String),
    /// The list names `none`.
    Relay,
}

impl ListedAuthority {
    /// The reading of a `membership_authority` tag value, `None` when the list
    /// has no such tag. A key is compared and returned in lowercase.
    pub fn from_tag(value: Option<&str>) -> Self {
        match value {
            None => Self::Unchanged,
            Some("none") => Self::Relay,
            Some(key) => Self::Key(key.to_ascii_lowercase()),
        }
    }

    /// Who is the channel's authority once a list signed by `signer` (the
    /// authority until it) is in force: the signer when the list names no one or
    /// itself, the key it names, or nobody (`None`) for a channel back with the
    /// relay.
    pub fn authority_after(&self, signer: &str) -> Option<String> {
        match self {
            Self::Unchanged => Some(signer.to_ascii_lowercase()),
            Self::Key(key) => Some(key.clone()),
            Self::Relay => None,
        }
    }
}

impl From<&Option<NextAuthority>> for ListedAuthority {
    fn from(next: &Option<NextAuthority>) -> Self {
        match next {
            None => Self::Unchanged,
            Some(NextAuthority::Key(key)) => Self::Key(key.clone()),
            Some(NextAuthority::Relay) => Self::Relay,
        }
    }
}

/// A well-formed authority list.
///
/// To remember the held list durably, store the raw event and parse it
/// again on load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityList {
    /// The list event's id.
    pub id: EventId,
    /// The list event's `created_at`, in Unix seconds.
    pub created_at: u64,
    /// The channel type from the list's `t` tag.
    pub channel_type: ChannelType,
    /// The channel creator from the list's `P` tag, as lowercase hex.
    pub creator: String,
    /// The list's `valid_until`, if it has one.
    pub valid_until: Option<u64>,
    /// The list's `membership_authority`, if it has one.
    pub next_authority: Option<NextAuthority>,
    /// Members by lowercase hex key.
    pub members: BTreeMap<String, MemberRole>,
}

impl AuthorityList {
    /// What the list says about the channel's authority.
    pub fn listed_authority(&self) -> ListedAuthority {
        ListedAuthority::from(&self.next_authority)
    }

    /// This list's position in NIP-01 ordering.
    pub fn head(&self) -> ListHead {
        ListHead {
            created_at: self.created_at,
            id: self.id,
        }
    }

    /// What this list grants at `now`, as a reader outside the relay
    /// judges it (reader algorithm steps 6 to 8). `valid_until` is
    /// inclusive: the list still grants at `now == valid_until`, and grants
    /// nothing from the next second.
    pub fn grant(&self, now: u64) -> Grant<'_> {
        match self.valid_until {
            None => Grant::NoValidUntil,
            Some(valid_until) if now > valid_until => Grant::Expired,
            Some(_) => Grant::Members(&self.members),
        }
    }
}

/// Whether a list dated `created_at` is too far ahead of `now` to act on.
pub fn is_from_future(created_at: u64, now: u64) -> bool {
    created_at > now.saturating_add(MAX_FUTURE_SKEW_SECS)
}

/// Check a kind:39002 against the pin and return the list it carries
/// (reader algorithm step 1).
///
/// This checks `event.pubkey` against the pin but not the id or signature,
/// for callers such as the relay that verified the event on ingest. A reader
/// judging events from anywhere else uses [`Reader::observe`], which
/// verifies them. `d`, `t`, `P`, `community`, `valid_until` and
/// `membership_authority` must each be exactly `[name, value]`, and appear
/// at most once (`membership_authority`, `valid_until`) or exactly once
/// (the rest). Tags other than those and `p` are ignored.
pub fn parse_list(event: &Event, pin: &ListPin<'_>) -> Result<AuthorityList, MalformedList> {
    let creator = pin.creator.map(PublicKey::to_hex);
    parse(
        event,
        &pin.authority.to_hex(),
        &pin.channel(),
        creator.as_deref(),
    )
}

/// [`parse_list`] for a signer and creator given as lowercase hex, which a
/// moving pin can name even when the key isn't a valid curve point.
fn parse(
    event: &Event,
    signer: &str,
    pin: &ChannelPin<'_>,
    pinned_creator: Option<&str>,
) -> Result<AuthorityList, MalformedList> {
    if event.kind.as_u16() != KIND_NIP29_GROUP_MEMBERS as u16 {
        return Err(MalformedList::WrongKind);
    }
    if event.pubkey.to_hex() != signer {
        return Err(MalformedList::WrongSigner);
    }

    let mut channel = None;
    let mut community = None;
    let mut channel_type = None;
    let mut creator = None;
    let mut valid_until = None;
    let mut next_authority = None;
    let mut members = BTreeMap::new();

    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        let Some(name) = parts.first() else {
            continue;
        };
        // Single-value tags are exactly [name, value]; extras are malformed.
        let value = match parts {
            [_, value] => Some(value.as_str()),
            _ => None,
        };
        match name.as_str() {
            "d" => set_once(&mut channel, value, MalformedList::Channel)?,
            COMMUNITY_TAG => set_once(&mut community, value, MalformedList::Community)?,
            "t" => set_once(&mut channel_type, value, MalformedList::ChannelType)?,
            "P" => set_once(&mut creator, value, MalformedList::Creator)?,
            VALID_UNTIL_TAG => set_once(&mut valid_until, value, MalformedList::ValidUntil)?,
            MEMBERSHIP_AUTHORITY_TAG => {
                set_once(&mut next_authority, value, MalformedList::NextAuthority)?
            }
            "p" => {
                let [_, key, relay_hint, role] = parts else {
                    return Err(MalformedList::MemberTag);
                };
                if !is_lower_hex_key(key) || !relay_hint.is_empty() {
                    return Err(MalformedList::MemberTag);
                }
                let role = role
                    .parse::<MemberRole>()
                    .map_err(|_| MalformedList::MemberTag)?;
                if members.insert(key.clone(), role).is_some() {
                    return Err(MalformedList::DuplicateMember);
                }
            }
            _ => {}
        }
    }

    if channel != Some(pin.channel_id) {
        return Err(MalformedList::Channel);
    }
    if community != Some(pin.community.hyphenated().to_string().as_str()) {
        return Err(MalformedList::Community);
    }
    let channel_type = match channel_type {
        Some("stream") => ChannelType::Stream,
        Some("forum") => ChannelType::Forum,
        Some("group") => ChannelType::Group,
        _ => return Err(MalformedList::ChannelType),
    };
    if pin
        .channel_type
        .is_some_and(|pinned| pinned != channel_type)
    {
        return Err(MalformedList::ChannelType);
    }
    let creator = match creator {
        Some(key) if is_lower_hex_key(key) => key,
        _ => return Err(MalformedList::Creator),
    };
    if pinned_creator.is_some_and(|pinned| pinned != creator) {
        return Err(MalformedList::Creator);
    }
    let valid_until = valid_until
        .map(|value| parse_decimal(value).ok_or(MalformedList::ValidUntil))
        .transpose()?;
    let next_authority = next_authority
        .map(|value| match value {
            "none" => Ok(NextAuthority::Relay),
            key if is_lower_hex_key(key) => Ok(NextAuthority::Key(key.to_owned())),
            _ => Err(MalformedList::NextAuthority),
        })
        .transpose()?;
    if !members.values().any(|role| *role == MemberRole::Owner) {
        return Err(MalformedList::NoOwner);
    }

    Ok(AuthorityList {
        id: event.id,
        created_at: event.created_at.as_secs(),
        channel_type,
        creator: creator.to_owned(),
        valid_until,
        next_authority,
        members,
    })
}

/// Why a reader doesn't take a kind:39002 as its new held list (reader
/// algorithm steps 0 to 4).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ListRejection {
    /// The list is malformed and doesn't count toward the held list.
    #[error(transparent)]
    Malformed(#[from] MalformedList),
    /// The list is more than [`MAX_FUTURE_SKEW_SECS`] ahead of the clock.
    /// A reader sets it aside and observes it again later.
    #[error("list is dated more than 10 minutes in the future")]
    FromFuture,
    /// The list isn't newer than the held list, so it changes nothing.
    #[error("list is not newer than the current list")]
    NotNewer,
    /// The creator's upgrade, seen while a live authority other than the
    /// creator holds the channel and newer than the held list. A reader
    /// pinned to the creator sets it aside and observes it again once that
    /// chain ends at `none`. An upgrade that isn't newer than the held list
    /// is [`NotNewer`](ListRejection::NotNewer) instead, since it can never
    /// count.
    #[error("creator upgrade set aside while another authority holds the channel")]
    SetAside,
    /// A reader pinned to the creator, with no authority, saw a list from the
    /// creator that names no key: it grants nothing and doesn't count.
    #[error("list from the creator names no authority, so it grants nothing")]
    NotAnUpgrade,
    /// The [`ChannelPin`] names a creator other than the one the reader is
    /// pinned to. The reader refuses every list rather than choose one.
    #[error("channel pin names a different creator than the reader is pinned to")]
    CreatorMismatch,
    /// The channel went back to the relay and the reader isn't pinned to the
    /// creator, so no later list counts.
    #[error("the channel's authority chain ended at none")]
    ChainEnded,
}

/// Judge `event` against the pin and the newest valid list the reader
/// holds, at `now` (reader algorithm steps 1 to 4, with the pinned
/// authority as the only signer). Verifies the event's id and signature,
/// which is CPU-bound: in async code, call it from `spawn_blocking`, as for
/// [`crate::verify_event`].
///
/// On `Ok`, the returned list replaces the held list. The reader should
/// remember it durably so it never goes back to an older one. If its
/// [`next_authority`](AuthorityList::next_authority) names another key or
/// `none`, the caller moves the pin; a [`Reader`] does that itself and also
/// follows a creator pin (step 0).
pub fn observe(
    event: &Event,
    pin: &ListPin<'_>,
    held: Option<&ListHead>,
    now: u64,
) -> Result<AuthorityList, ListRejection> {
    crate::verify_event(event).map_err(|_| MalformedList::BadSignature)?;
    accept(event, pin, held, now)
}

/// [`observe`] without verifying the id or signature, for the relay, which
/// verified the event on ingest. Its accept rule is the reader's steps 1 to
/// 4 against the newest list it accepted, with the channel's current
/// authority as the pin. A list that hands the channel on is accepted here
/// like any other; the relay reads its `next_authority` to record the
/// change.
pub fn accept(
    event: &Event,
    pin: &ListPin<'_>,
    held: Option<&ListHead>,
    now: u64,
) -> Result<AuthorityList, ListRejection> {
    let list = parse_list(event, pin)?;
    check_timing(list, held, now)
}

/// Reader algorithm steps 2 and 3.
fn check_timing(
    list: AuthorityList,
    held: Option<&ListHead>,
    now: u64,
) -> Result<AuthorityList, ListRejection> {
    if is_from_future(list.created_at, now) {
        return Err(ListRejection::FromFuture);
    }
    match held {
        Some(held) if !list.head().is_newer_than(held) => Err(ListRejection::NotNewer),
        _ => Ok(list),
    }
}

/// A reader outside the relay: its pin, which moves when the channel
/// changes authorities, and the newest valid list it holds (`H`).
///
/// It applies reader algorithm steps 0 to 4 to each list it sees and
/// decides what the held list grants. To remember it durably, store all
/// three fields: `authority`, `creator`, and the held list as its raw event.
/// A reader that restarts from its original pin would go back to an older
/// list. On load, restore `authority` and `creator` as stored, and parse the
/// held event with [`parse_list`] pinned to its own signer (the event's
/// `pubkey`), not to the saved `authority`: after a handoff from `A` to `B`
/// the held list is `A`'s while `authority` is `B` (or `None` after a
/// handoff to `none`), so replaying it through [`Reader::observe`] would
/// fail with [`MalformedList::WrongSigner`]. If the store isn't fully
/// trusted, check the stored event with [`verify_event`](crate::verification::verify_event) before parsing it.
///
/// Step 0 takes the newest creator upgrade the reader has seen. Two
/// upgrades seen together, as in example 24, resolve to the newer: offer
/// the newest first. Seen one at a time, the older comes first and example
/// 23 applies: once it is held, the key it names holds the channel, and
/// another upgrade from the creator is set aside until that chain ends at
/// `none`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reader {
    /// `A`, the key that signs the channel's lists, as lowercase hex.
    /// `None` when a reader pinned to the creator hasn't found an
    /// authority, or the chain ended at `none`.
    pub authority: Option<String>,
    /// The creator's key, as lowercase hex, for a reader pinned to the
    /// creator. Such a reader follows the creator's upgrades while it has
    /// no authority (step 0), and requires `P` to be this key.
    pub creator: Option<String>,
    /// `H`, the newest valid list the reader holds.
    pub held: Option<AuthorityList>,
}

impl Reader {
    /// A reader pinned to the channel's authority. It follows handoffs from
    /// there; once one names `none`, it accepts no more lists.
    pub fn pinned_to_authority(authority: &PublicKey) -> Self {
        Self {
            authority: Some(authority.to_hex()),
            creator: None,
            held: None,
        }
    }

    /// A reader pinned to the channel's creator, with no authority yet. It
    /// follows the creator's upgrades, including one after the channel went
    /// back to the relay. For a channel created with an authority, pin the
    /// authority.
    pub fn pinned_to_creator(creator: &PublicKey) -> Self {
        Self {
            authority: None,
            creator: Some(creator.to_hex()),
            held: None,
        }
    }

    /// [`observe`] for a moving pin: judge `event` at `now` (steps 0 to 4),
    /// verifying its id and signature, and on `Ok` take it as `H` and move
    /// the pin if it names another authority. Rejected lists change nothing.
    pub fn observe(
        &mut self,
        event: &Event,
        channel: &ChannelPin<'_>,
        now: u64,
    ) -> Result<&AuthorityList, ListRejection> {
        crate::verify_event(event).map_err(|_| MalformedList::BadSignature)?;
        self.accept(event, channel, now)
    }

    /// [`Reader::observe`] without verifying the id or signature.
    pub fn accept(
        &mut self,
        event: &Event,
        channel: &ChannelPin<'_>,
        now: u64,
    ) -> Result<&AuthorityList, ListRejection> {
        let signer = event.pubkey.to_hex();
        let channel_creator = channel.creator.map(PublicKey::to_hex);
        if let (Some(pinned), Some(named)) = (self.creator.as_deref(), channel_creator.as_deref()) {
            if pinned != named {
                return Err(ListRejection::CreatorMismatch);
            }
        }
        let pinned_creator = self.creator.as_deref().or(channel_creator.as_deref());
        let parse = |signer: &str| parse(event, signer, channel, pinned_creator);

        let list = match (self.authority.as_deref(), self.creator.as_deref()) {
            (Some(authority), creator) => {
                if creator == Some(signer.as_str()) && authority != signer {
                    // The creator, while another authority holds the
                    // channel: an upgrade waits for that chain to end. One
                    // that isn't newer than H can never count, so it is
                    // refused rather than set aside.
                    let list = parse(&signer)?;
                    return match list.next_authority {
                        Some(NextAuthority::Key(_)) => match self.held.as_ref() {
                            Some(held) if !list.head().is_newer_than(&held.head()) => {
                                Err(ListRejection::NotNewer)
                            }
                            _ => Err(ListRejection::SetAside),
                        },
                        Some(NextAuthority::Relay) | None => Err(MalformedList::WrongSigner.into()),
                    };
                }
                parse(authority)?
            }
            (None, Some(creator)) => {
                // Step 0: only an upgrade from the creator counts.
                let list = parse(creator)?;
                if !matches!(list.next_authority, Some(NextAuthority::Key(_))) {
                    return Err(ListRejection::NotAnUpgrade);
                }
                list
            }
            (None, None) => return Err(ListRejection::ChainEnded),
        };
        let list = check_timing(
            list,
            self.held.as_ref().map(AuthorityList::head).as_ref(),
            now,
        )?;

        // Step 4: the list becomes H, and may move the pin.
        match &list.next_authority {
            Some(NextAuthority::Key(next)) => self.authority = Some(next.clone()),
            Some(NextAuthority::Relay) => self.authority = None,
            None => {}
        }
        Ok(self.held.insert(list))
    }

    /// What the held list grants at `now` (reader algorithm steps 5 to 8).
    pub fn grant(&self, now: u64) -> Grant<'_> {
        grant(self.held.as_ref(), now)
    }
}

/// What the held list grants (reader algorithm steps 5 to 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant<'a> {
    /// The reader holds no list.
    NoList,
    /// The held list has no `valid_until`.
    NoValidUntil,
    /// The held list's `valid_until` has passed. The reader never falls back
    /// to an older list.
    Expired,
    /// Members by lowercase hex key, at the roles the list gives them.
    Members(&'a BTreeMap<String, MemberRole>),
}

impl Grant<'_> {
    /// The role the list grants `key` (lowercase hex), if any.
    pub fn role_of(&self, key: &str) -> Option<MemberRole> {
        match self {
            Self::Members(members) => members.get(key).copied(),
            Self::NoList | Self::NoValidUntil | Self::Expired => None,
        }
    }
}

/// What `held` grants at `now` (reader algorithm steps 5 to 8).
pub fn grant(held: Option<&AuthorityList>, now: u64) -> Grant<'_> {
    held.map_or(Grant::NoList, |list| list.grant(now))
}

/// Whether `value` is a 64-character lowercase hex key.
pub fn is_lower_hex_key(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn set_once<'a>(
    slot: &mut Option<&'a str>,
    value: Option<&'a str>,
    error: MalformedList,
) -> Result<(), MalformedList> {
    match (slot.is_some(), value) {
        (false, Some(value)) => {
            *slot = Some(value);
            Ok(())
        }
        _ => Err(error),
    }
}

/// A `valid_until` value: digits only, no sign or leading zeros, at most
/// 2^63−1.
fn parse_decimal(value: &str) -> Option<u64> {
    let digits_only = !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    let leading_zero = value.len() > 1 && value.starts_with('0');
    if !digits_only || leading_zero {
        return None;
    }
    value
        .parse::<i64>()
        .ok()
        .and_then(|n| u64::try_from(n).ok())
}

#[cfg(test)]
mod tests {
    //! The spec's examples table, one test each, plus the well-formed rules
    //! the table doesn't spell out and the changing-authorities rules.

    use super::*;

    /// The one reading of a list's `membership_authority` tag: none leaves the
    /// authority as it is (the signer, for a list its authority signs), a key
    /// hands the channel on or, for the signer's own key, changes nothing, and
    /// `none` gives the channel back to the relay.
    /// Mutation: read an absent tag as the relay, or `none` as a key → RED.
    #[test]
    fn a_lists_authority_is_read_from_its_tag_alone() {
        let signer = "ab".repeat(32);
        let other = "cd".repeat(32);
        let after = |tag: Option<&str>| ListedAuthority::from_tag(tag).authority_after(&signer);
        assert_eq!(after(None), Some(signer.clone()));
        assert_eq!(after(Some(&signer)), Some(signer.clone()));
        assert_eq!(after(Some(&other)), Some(other.clone()));
        assert_eq!(after(Some("none")), None);
        assert_eq!(
            ListedAuthority::from_tag(Some(&other.to_uppercase())),
            ListedAuthority::Key(other)
        );
        assert_eq!(ListedAuthority::from_tag(None), ListedAuthority::Unchanged);
    }
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    const T: u64 = 1_769_990_000;
    const CHANNEL: &str = "6f1c1f8e-3c2a-4b6e-9d43-2a7c5e8b9f10";
    const COMMUNITY: &str = "0b7e2a54-9c1d-4f3e-8a6b-5d2c7e9f1a38";

    struct Fixture {
        authority: Keys,
        authority_pk: PublicKey,
        community: Uuid,
        creator: String,
        owner: String,
        member: String,
    }

    impl Fixture {
        fn new() -> Self {
            let authority = Keys::generate();
            let authority_pk = authority.public_key();
            Self {
                authority,
                authority_pk,
                community: COMMUNITY.parse().expect("uuid"),
                creator: Keys::generate().public_key().to_hex(),
                owner: Keys::generate().public_key().to_hex(),
                member: Keys::generate().public_key().to_hex(),
            }
        }

        fn pin(&self) -> ListPin<'_> {
            ListPin {
                authority: &self.authority_pk,
                channel_id: CHANNEL,
                community: &self.community,
                channel_type: None,
                creator: None,
            }
        }

        fn channel(&self) -> ChannelPin<'_> {
            self.pin().channel()
        }

        /// A well-formed list signed by `keys`, naming `next` as the next
        /// authority when it is `Some` (a lowercase hex key or `none`).
        fn handoff(&self, keys: &Keys, created_at: u64, next: Option<&str>) -> Event {
            let tags = match next {
                Some(next) => with_tag(self.tags(), &[MEMBERSHIP_AUTHORITY_TAG, next]),
                None => self.tags(),
            };
            sign(keys, created_at, tags)
        }

        /// A well-formed list's tags: owner and member, valid an hour past `T`.
        fn tags(&self) -> Vec<Vec<String>> {
            [
                vec!["d", CHANNEL],
                vec!["t", "stream"],
                vec!["P", &self.creator],
                vec!["community", COMMUNITY],
                vec!["valid_until", &(T + 3600).to_string()],
                vec!["p", &self.owner, "", "owner"],
                vec!["p", &self.member, "", "member"],
            ]
            .into_iter()
            .map(|tag| tag.into_iter().map(str::to_owned).collect())
            .collect()
        }

        fn list(&self, created_at: u64, tags: Vec<Vec<String>>) -> Event {
            sign(&self.authority, created_at, tags)
        }
    }

    fn sign(keys: &Keys, created_at: u64, tags: Vec<Vec<String>>) -> Event {
        let tags = tags
            .into_iter()
            .map(|tag| Tag::parse(tag).expect("tag"))
            .collect::<Vec<_>>();
        EventBuilder::new(Kind::Custom(KIND_NIP29_GROUP_MEMBERS as u16), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign")
    }

    fn with_tag(mut tags: Vec<Vec<String>>, tag: &[&str]) -> Vec<Vec<String>> {
        tags.push(tag.iter().map(|part| (*part).to_owned()).collect());
        tags
    }

    fn without(tags: Vec<Vec<String>>, name: &str) -> Vec<Vec<String>> {
        tags.into_iter().filter(|tag| tag[0] != name).collect()
    }

    fn held(f: &Fixture, event: &Event) -> AuthorityList {
        parse_list(event, &f.pin()).expect("well-formed")
    }

    /// Two lists at the same `created_at`, returned (lower id, higher id).
    fn same_second_pair(f: &Fixture, created_at: u64) -> (Event, Event) {
        let a = f.list(created_at, f.tags());
        let b = f.list(created_at, with_tag(f.tags(), &["x", "salt"]));
        if a.id.as_bytes() < b.id.as_bytes() {
            (a, b)
        } else {
            (b, a)
        }
    }

    #[test]
    fn example_1_first_list_becomes_held_and_grants() {
        let f = Fixture::new();
        let event = f.list(T - 60, f.tags());
        let Ok(list) = observe(&event, &f.pin(), None, T) else {
            panic!("expected the list to become H");
        };
        let grant = grant(Some(&list), T);
        assert_eq!(grant.role_of(&f.owner), Some(MemberRole::Owner));
        assert_eq!(grant.role_of(&f.member), Some(MemberRole::Member));
        assert_eq!(grant.role_of(&f.creator), None);
    }

    #[test]
    fn example_2_older_list_is_ignored() {
        let f = Fixture::new();
        let h = held(&f, &f.list(T - 60, f.tags()));
        let older = f.list(T - 120, f.tags());
        assert_eq!(
            observe(&older, &f.pin(), Some(&h.head()), T),
            Err(ListRejection::NotNewer)
        );
    }

    #[test]
    fn example_3_same_second_lower_id_becomes_held() {
        let f = Fixture::new();
        let (lower, higher) = same_second_pair(&f, T - 60);
        let h = held(&f, &higher);
        assert!(matches!(
            observe(&lower, &f.pin(), Some(&h.head()), T),
            Ok(list) if list.id == lower.id
        ));
    }

    #[test]
    fn example_4_same_second_higher_id_is_ignored() {
        let f = Fixture::new();
        let (lower, higher) = same_second_pair(&f, T - 60);
        let h = held(&f, &lower);
        assert_eq!(
            observe(&higher, &f.pin(), Some(&h.head()), T),
            Err(ListRejection::NotNewer)
        );
    }

    #[test]
    fn the_held_list_itself_is_not_newer() {
        let f = Fixture::new();
        let event = f.list(T - 60, f.tags());
        let h = held(&f, &event);
        assert_eq!(
            observe(&event, &f.pin(), Some(&h.head()), T),
            Err(ListRejection::NotNewer)
        );
    }

    #[test]
    fn example_5_list_signed_by_another_key_is_malformed() {
        let f = Fixture::new();
        let event = sign(&Keys::generate(), T - 60, f.tags());
        assert_eq!(
            observe(&event, &f.pin(), None, T),
            Err(ListRejection::Malformed(MalformedList::WrongSigner))
        );
    }

    #[test]
    fn observe_rejects_a_forged_signature_or_id() {
        let f = Fixture::new();
        let event = f.list(T - 60, f.tags());

        let mut forged_sig = event.clone();
        let stranger = Keys::generate().public_key().to_hex();
        let other = f.list(T - 61, with_tag(f.tags(), &["p", &stranger, "", "admin"]));
        forged_sig.sig = other.sig;
        assert_eq!(
            observe(&forged_sig, &f.pin(), None, T),
            Err(ListRejection::Malformed(MalformedList::BadSignature))
        );

        let mut forged_id = event.clone();
        forged_id.id = EventId::from_byte_array([0; 32]);
        assert_eq!(
            observe(&forged_id, &f.pin(), None, T),
            Err(ListRejection::Malformed(MalformedList::BadSignature))
        );

        // A forged member list under the authority's pubkey is refused too.
        let mut forged_members = event.clone();
        forged_members.tags = other.tags.clone();
        assert_eq!(
            observe(&forged_members, &f.pin(), None, T),
            Err(ListRejection::Malformed(MalformedList::BadSignature))
        );

        // accept() is for events the relay already verified.
        assert!(accept(&forged_sig, &f.pin(), None, T).is_ok());
    }

    #[test]
    fn example_6_other_community_is_malformed() {
        let f = Fixture::new();
        let tags = with_tag(
            without(f.tags(), "community"),
            &["community", "a3f9e2c1-7b4d-4e8a-b2c6-9d1e0f3a5b7c"],
        );
        assert_eq!(
            parse_list(&f.list(T - 60, tags), &f.pin()),
            Err(MalformedList::Community)
        );
    }

    #[test]
    fn example_7_key_named_twice_is_malformed() {
        let f = Fixture::new();
        let tags = with_tag(f.tags(), &["p", &f.member, "", "admin"]);
        assert_eq!(
            parse_list(&f.list(T - 60, tags), &f.pin()),
            Err(MalformedList::DuplicateMember)
        );
    }

    #[test]
    fn example_8_no_owner_is_malformed() {
        let f = Fixture::new();
        let tags = f
            .tags()
            .into_iter()
            .filter(|tag| tag.get(3).map(String::as_str) != Some("owner"))
            .collect();
        assert_eq!(
            parse_list(&f.list(T - 60, tags), &f.pin()),
            Err(MalformedList::NoOwner)
        );
    }

    #[test]
    fn example_9_unknown_role_is_malformed() {
        let f = Fixture::new();
        let stranger = Keys::generate().public_key().to_hex();
        let tags = with_tag(f.tags(), &["p", &stranger, "", "superuser"]);
        assert_eq!(
            parse_list(&f.list(T - 60, tags), &f.pin()),
            Err(MalformedList::MemberTag)
        );
    }

    #[test]
    fn example_9a_bare_t_or_two_p_tags_are_malformed() {
        let f = Fixture::new();
        let bare_t = with_tag(without(f.tags(), "t"), &["t"]);
        assert_eq!(
            parse_list(&f.list(T - 60, bare_t), &f.pin()),
            Err(MalformedList::ChannelType)
        );
        let two_creators = with_tag(f.tags(), &["P", &f.owner]);
        assert_eq!(
            parse_list(&f.list(T - 60, two_creators), &f.pin()),
            Err(MalformedList::Creator)
        );
    }

    #[test]
    fn example_9b_type_other_than_the_known_one_is_malformed() {
        let f = Fixture::new();
        let pin = ListPin {
            channel_type: Some(ChannelType::Group),
            ..f.pin()
        };
        assert_eq!(
            parse_list(&f.list(T - 60, f.tags()), &pin),
            Err(MalformedList::ChannelType)
        );
    }

    #[test]
    fn example_9c_member_tag_without_relay_hint_is_malformed() {
        let f = Fixture::new();
        let stranger = Keys::generate().public_key().to_hex();
        let tags = with_tag(f.tags(), &["p", &stranger, "member"]);
        assert_eq!(
            parse_list(&f.list(T - 60, tags), &f.pin()),
            Err(MalformedList::MemberTag)
        );
    }

    #[test]
    fn example_9d_single_value_tag_with_extra_element_is_malformed() {
        let f = Fixture::new();
        let cases: [(&str, &[&str], MalformedList); 5] = [
            ("d", &["d", CHANNEL, "extra"], MalformedList::Channel),
            (
                "community",
                &["community", COMMUNITY, "extra"],
                MalformedList::Community,
            ),
            ("t", &["t", "stream", "extra"], MalformedList::ChannelType),
            ("P", &["P", &f.creator, "extra"], MalformedList::Creator),
            (
                "valid_until",
                &["valid_until", "1770076400", ""],
                MalformedList::ValidUntil,
            ),
        ];
        for (name, tag, error) in cases {
            let tags = with_tag(without(f.tags(), name), tag);
            assert_eq!(
                parse_list(&f.list(T, tags), &f.pin()),
                Err(error),
                "{tag:?}"
            );
        }
    }

    #[test]
    fn example_10_list_from_the_future_waits() {
        let f = Fixture::new();
        let event = f.list(T + 3600, f.tags());
        assert_eq!(
            observe(&event, &f.pin(), None, T),
            Err(ListRejection::FromFuture)
        );
        // Within ten minutes of the clock it is no longer set aside.
        assert!(observe(&event, &f.pin(), None, T + 3600 - MAX_FUTURE_SKEW_SECS).is_ok());
        assert_eq!(
            observe(&event, &f.pin(), None, T + 3600 - MAX_FUTURE_SKEW_SECS - 1),
            Err(ListRejection::FromFuture)
        );
    }

    #[test]
    fn example_11_no_valid_until_becomes_held_and_grants_nothing() {
        let f = Fixture::new();
        let event = f.list(T - 60, without(f.tags(), "valid_until"));
        let Ok(list) = observe(&event, &f.pin(), None, T) else {
            panic!("expected the list to become H");
        };
        assert_eq!(grant(Some(&list), T), Grant::NoValidUntil);
        assert_eq!(grant(Some(&list), T).role_of(&f.owner), None);
    }

    #[test]
    fn example_12_expired_held_list_grants_nothing() {
        let f = Fixture::new();
        let tags = with_tag(
            without(f.tags(), "valid_until"),
            &["valid_until", &(T - 1).to_string()],
        );
        let h = held(&f, &f.list(T - 60, tags));
        assert_eq!(grant(Some(&h), T), Grant::Expired);
        assert_eq!(
            grant(Some(&h), T - 1).role_of(&f.owner),
            Some(MemberRole::Owner)
        );
    }

    #[test]
    fn example_13_older_fresh_list_does_not_revive_an_expired_one() {
        let f = Fixture::new();
        let expired_tags = with_tag(
            without(f.tags(), "valid_until"),
            &["valid_until", &(T - 1).to_string()],
        );
        let h = held(&f, &f.list(T - 60, expired_tags));
        let older = f.list(T - 120, f.tags());
        assert_eq!(
            observe(&older, &f.pin(), Some(&h.head()), T),
            Err(ListRejection::NotNewer)
        );
        assert_eq!(grant(Some(&h), T), Grant::Expired);
    }

    #[test]
    fn example_14_newer_list_drops_a_member() {
        let f = Fixture::new();
        let h = held(&f, &f.list(T - 60, f.tags()));
        assert_eq!(
            grant(Some(&h), T).role_of(&f.member),
            Some(MemberRole::Member)
        );
        let tags = f
            .tags()
            .into_iter()
            .filter(|tag| tag.get(1) != Some(&f.member))
            .collect();
        let Ok(list) = observe(&f.list(T - 30, tags), &f.pin(), Some(&h.head()), T) else {
            panic!("expected the newer list to become H");
        };
        assert_eq!(grant(Some(&list), T).role_of(&f.member), None);
        assert_eq!(
            grant(Some(&list), T).role_of(&f.owner),
            Some(MemberRole::Owner)
        );
    }

    #[test]
    fn no_list_grants_nothing() {
        assert_eq!(grant(None, T), Grant::NoList);
        assert_eq!(grant(None, T).role_of(&"a".repeat(64)), None);
    }

    #[test]
    fn a_well_formed_list_parses_with_every_field() {
        let f = Fixture::new();
        let event = f.list(T - 60, with_tag(f.tags(), &["unknown", "ignored"]));
        let creator = PublicKey::from_hex(&f.creator).expect("key");
        let pin = ListPin {
            channel_type: Some(ChannelType::Stream),
            creator: Some(&creator),
            ..f.pin()
        };
        let list = parse_list(&event, &pin).expect("well-formed");
        assert_eq!(list.id, event.id);
        assert_eq!(list.created_at, T - 60);
        assert_eq!(list.channel_type, ChannelType::Stream);
        assert_eq!(list.creator, f.creator);
        assert_eq!(list.valid_until, Some(T + 3600));
        assert_eq!(list.members.len(), 2);
    }

    #[test]
    fn every_role_is_accepted() {
        let f = Fixture::new();
        let mut tags = f.tags();
        for role in ["admin", "guest", "bot", "writer"] {
            let key = Keys::generate().public_key().to_hex();
            tags = with_tag(tags, &["p", &key, "", role]);
        }
        let list = parse_list(&f.list(T, tags), &f.pin()).expect("well-formed");
        let mut roles = list
            .members
            .values()
            .map(|role| role.as_str())
            .collect::<Vec<_>>();
        roles.sort_unstable();
        assert_eq!(
            roles,
            ["admin", "bot", "guest", "member", "owner", "writer"]
        );
        for (key, role) in &list.members {
            assert_eq!(grant(Some(&list), T).role_of(key), Some(*role));
        }
    }

    #[test]
    fn wrong_kind_is_malformed() {
        let f = Fixture::new();
        let tags = f.tags().into_iter().map(|t| Tag::parse(t).expect("tag"));
        let event = EventBuilder::new(Kind::Custom(39000), "")
            .tags(tags)
            .sign_with_keys(&f.authority)
            .expect("sign");
        assert_eq!(parse_list(&event, &f.pin()), Err(MalformedList::WrongKind));
    }

    #[test]
    fn channel_tag_must_be_single_and_match() {
        let f = Fixture::new();
        let other = with_tag(without(f.tags(), "d"), &["d", "other-channel"]);
        assert_eq!(
            parse_list(&f.list(T, other), &f.pin()),
            Err(MalformedList::Channel)
        );
        let twice = with_tag(f.tags(), &["d", CHANNEL]);
        assert_eq!(
            parse_list(&f.list(T, twice), &f.pin()),
            Err(MalformedList::Channel)
        );
        assert_eq!(
            parse_list(&f.list(T, without(f.tags(), "d")), &f.pin()),
            Err(MalformedList::Channel)
        );
    }

    #[test]
    fn community_tag_must_be_the_lowercase_hyphenated_uuid() {
        let f = Fixture::new();
        for value in [COMMUNITY.to_uppercase(), COMMUNITY.replace('-', "")] {
            let tags = with_tag(without(f.tags(), "community"), &["community", &value]);
            assert_eq!(
                parse_list(&f.list(T, tags), &f.pin()),
                Err(MalformedList::Community),
                "community = {value:?}"
            );
        }
    }

    #[test]
    fn community_tag_must_be_single() {
        let f = Fixture::new();
        let twice = with_tag(f.tags(), &["community", COMMUNITY]);
        assert_eq!(
            parse_list(&f.list(T, twice), &f.pin()),
            Err(MalformedList::Community)
        );
        assert_eq!(
            parse_list(&f.list(T, without(f.tags(), "community")), &f.pin()),
            Err(MalformedList::Community)
        );
    }

    #[test]
    fn channel_type_must_be_stream_forum_or_group() {
        let f = Fixture::new();
        for (value, ok) in [
            ("stream", true),
            ("forum", true),
            ("group", true),
            ("dm", false),
            ("system", false),
            ("workflow", false),
            ("Stream", false),
        ] {
            let tags = with_tag(without(f.tags(), "t"), &["t", value]);
            assert_eq!(
                parse_list(&f.list(T, tags), &f.pin()).is_ok(),
                ok,
                "t = {value}"
            );
        }
        // A label t tag after the type makes two t tags.
        let labelled = with_tag(f.tags(), &["t", "design"]);
        assert_eq!(
            parse_list(&f.list(T, labelled), &f.pin()),
            Err(MalformedList::ChannelType)
        );
    }

    #[test]
    fn creator_must_be_lowercase_hex_and_match_when_known() {
        let f = Fixture::new();
        let upper = with_tag(without(f.tags(), "P"), &["P", &f.creator.to_uppercase()]);
        assert_eq!(
            parse_list(&f.list(T, upper), &f.pin()),
            Err(MalformedList::Creator)
        );
        assert_eq!(
            parse_list(&f.list(T, without(f.tags(), "P")), &f.pin()),
            Err(MalformedList::Creator)
        );
        let owner = PublicKey::from_hex(&f.owner).expect("key");
        let pin = ListPin {
            creator: Some(&owner),
            ..f.pin()
        };
        assert_eq!(
            parse_list(&f.list(T, f.tags()), &pin),
            Err(MalformedList::Creator)
        );
    }

    #[test]
    fn valid_until_must_be_one_decimal_integer() {
        let f = Fixture::new();
        for value in [
            "",
            "+5",
            "-5",
            "1.5",
            "0x10",
            " 5",
            "0123",
            "00",
            "9223372036854775808",
            "99999999999999999999999",
        ] {
            let tags = with_tag(without(f.tags(), "valid_until"), &["valid_until", value]);
            assert_eq!(
                parse_list(&f.list(T, tags), &f.pin()),
                Err(MalformedList::ValidUntil),
                "valid_until = {value:?}"
            );
        }
        let twice = with_tag(f.tags(), &["valid_until", &(T + 7200).to_string()]);
        assert_eq!(
            parse_list(&f.list(T, twice), &f.pin()),
            Err(MalformedList::ValidUntil)
        );
        for (value, parsed) in [("0", 0), ("9223372036854775807", i64::MAX as u64)] {
            let tags = with_tag(without(f.tags(), "valid_until"), &["valid_until", value]);
            assert_eq!(
                parse_list(&f.list(T, tags), &f.pin()).map(|list| list.valid_until),
                Ok(Some(parsed)),
                "valid_until = {value:?}"
            );
        }
        let bare = with_tag(without(f.tags(), "valid_until"), &["valid_until"]);
        assert_eq!(
            parse_list(&f.list(T, bare), &f.pin()),
            Err(MalformedList::ValidUntil)
        );
    }

    #[test]
    fn member_tags_need_the_exact_shape() {
        let f = Fixture::new();
        let key = Keys::generate().public_key().to_hex();
        let bad: [&[&str]; 6] = [
            &["p", &key, "", "member", "extra"],
            &["p", &key, "wss://relay.example.org", "member"],
            &["p", &key.to_uppercase(), "", "member"],
            &["p", &key[..63], "", "member"],
            &["p", &key, "", "Member"],
            &["p", &key],
        ];
        for tag in bad {
            assert_eq!(
                parse_list(&f.list(T, with_tag(f.tags(), tag)), &f.pin()),
                Err(MalformedList::MemberTag),
                "{tag:?}"
            );
        }
    }

    fn hex(keys: &Keys) -> String {
        keys.public_key().to_hex()
    }

    /// A fixture whose creator is a key that can sign, and that key.
    fn with_creator() -> (Fixture, Keys) {
        let mut f = Fixture::new();
        let creator = Keys::generate();
        f.creator = hex(&creator);
        (f, creator)
    }

    fn observed_id(
        reader: &mut Reader,
        f: &Fixture,
        event: &Event,
        now: u64,
    ) -> Result<EventId, ListRejection> {
        reader.observe(event, &f.channel(), now).map(|list| list.id)
    }

    /// A reader pinned to `A` that holds `A`'s list at `T - 60`.
    fn authority_reader(f: &Fixture) -> Reader {
        let mut reader = Reader::pinned_to_authority(&f.authority_pk);
        let first = f.list(T - 60, f.tags());
        assert_eq!(observed_id(&mut reader, f, &first, T), Ok(first.id));
        reader
    }

    #[test]
    fn example_15_handoff_list_becomes_held_and_moves_the_pin() {
        let f = Fixture::new();
        let b = Keys::generate();
        let mut reader = authority_reader(&f);
        let handoff = f.handoff(&f.authority, T - 30, Some(&hex(&b)));
        assert_eq!(observed_id(&mut reader, &f, &handoff, T), Ok(handoff.id));
        assert_eq!(reader.authority, Some(hex(&b)));
        assert_eq!(
            reader.grant(T).role_of(&f.owner),
            Some(MemberRole::Owner),
            "the handoff list grants like any other"
        );
        assert_eq!(
            reader.held.as_ref().and_then(|l| l.next_authority.clone()),
            Some(NextAuthority::Key(hex(&b)))
        );
    }

    #[test]
    fn example_16_list_from_the_outgoing_authority_is_malformed() {
        let f = Fixture::new();
        let b = Keys::generate();
        let mut reader = authority_reader(&f);
        let handoff = f.handoff(&f.authority, T - 30, Some(&hex(&b)));
        observed_id(&mut reader, &f, &handoff, T).expect("handoff");
        let before = reader.clone();
        let late = f.list(T - 10, f.tags());
        assert_eq!(
            reader.observe(&late, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::Malformed(MalformedList::WrongSigner))
        );
        assert_eq!(reader, before);
    }

    #[test]
    fn example_17_list_from_the_new_authority_older_than_the_handoff_is_ignored() {
        let f = Fixture::new();
        let b = Keys::generate();
        let mut reader = authority_reader(&f);
        let handoff = f.handoff(&f.authority, T - 30, Some(&hex(&b)));
        observed_id(&mut reader, &f, &handoff, T).expect("handoff");
        let older = f.handoff(&b, T - 45, None);
        assert_eq!(
            reader.observe(&older, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::NotNewer)
        );
        let newer = f.handoff(&b, T - 20, None);
        assert_eq!(observed_id(&mut reader, &f, &newer, T), Ok(newer.id));
    }

    #[test]
    fn example_27_a_reader_that_missed_a_handoff_catches_up() {
        let f = Fixture::new();
        let k2 = Keys::generate();
        let mut reader = authority_reader(&f);
        let handoff = f.handoff(&f.authority, T - 30, Some(&hex(&k2)));
        let k2_list = f.handoff(&k2, T - 10, None);
        // Before it catches up, `K2`'s list isn't from the pinned authority.
        let before = reader.clone();
        assert_eq!(
            reader.observe(&k2_list, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::Malformed(MalformedList::WrongSigner))
        );
        assert_eq!(reader, before);
        // It asks for the list `K1` signed, gets the handoff, then follows it.
        assert_eq!(observed_id(&mut reader, &f, &handoff, T), Ok(handoff.id));
        assert_eq!(reader.authority, Some(hex(&k2)));
        assert_eq!(observed_id(&mut reader, &f, &k2_list, T), Ok(k2_list.id));
        assert_eq!(reader.grant(T).role_of(&f.owner), Some(MemberRole::Owner));
    }

    #[test]
    fn example_18_handoff_to_none_grants_until_valid_until_and_ends_the_chain() {
        let f = Fixture::new();
        let mut reader = authority_reader(&f);
        let handoff = f.handoff(&f.authority, T - 30, Some("none"));
        assert_eq!(observed_id(&mut reader, &f, &handoff, T), Ok(handoff.id));
        assert_eq!(reader.authority, None);
        assert_eq!(reader.grant(T).role_of(&f.owner), Some(MemberRole::Owner));
        assert_eq!(
            reader.grant(T + 3600).role_of(&f.owner),
            Some(MemberRole::Owner)
        );
        assert_eq!(reader.grant(T + 3601), Grant::Expired);

        // No later list counts: not the old authority's, not anyone's.
        let before = reader.clone();
        for signer in [&f.authority, &Keys::generate()] {
            let later = f.handoff(signer, T - 10, None);
            assert_eq!(
                reader.observe(&later, &f.channel(), T).map(|l| l.id),
                Err(ListRejection::ChainEnded)
            );
        }
        assert_eq!(reader, before);
    }

    #[test]
    fn example_19_creator_upgrade_becomes_held_and_moves_the_pin() {
        let (f, x) = with_creator();
        let k = Keys::generate();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        let upgrade = f.handoff(&x, T - 60, Some(&hex(&k)));
        assert_eq!(observed_id(&mut reader, &f, &upgrade, T), Ok(upgrade.id));
        assert_eq!(reader.authority, Some(hex(&k)));
        assert_eq!(reader.grant(T).role_of(&f.owner), Some(MemberRole::Owner));
        // From here the new authority signs, and the creator's lists wait.
        let next = f.handoff(&k, T - 30, None);
        assert_eq!(observed_id(&mut reader, &f, &next, T), Ok(next.id));
    }

    #[test]
    fn example_20_creator_list_without_an_authority_grants_nothing() {
        let (f, x) = with_creator();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        for next in [None, Some("none")] {
            let relay_era = f.handoff(&x, T - 60, next);
            assert_eq!(
                reader.observe(&relay_era, &f.channel(), T).map(|l| l.id),
                Err(ListRejection::NotAnUpgrade),
                "{next:?}"
            );
            assert_eq!(reader.held, None);
            assert_eq!(reader.grant(T), Grant::NoList);
        }
        assert_eq!(reader.authority, None);
    }

    #[test]
    fn example_21_upgrade_signed_by_another_owner_is_malformed() {
        let (f, x) = with_creator();
        let o = Keys::generate();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        let upgrade = f.handoff(&o, T - 60, Some(&hex(&o)));
        assert_eq!(
            reader.observe(&upgrade, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::Malformed(MalformedList::WrongSigner))
        );
        assert_eq!(reader.held, None);
    }

    #[test]
    fn example_22_creator_upgrade_after_the_chain_ended_at_none_is_followed() {
        let (f, x) = with_creator();
        let (k1, k2) = (Keys::generate(), Keys::generate());
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        for event in [
            f.handoff(&x, T - 90, Some(&hex(&k1))),
            f.handoff(&k1, T - 60, Some("none")),
        ] {
            observed_id(&mut reader, &f, &event, T).expect("chain");
        }
        assert_eq!(reader.authority, None);
        let upgrade = f.handoff(&x, T - 30, Some(&hex(&k2)));
        assert_eq!(observed_id(&mut reader, &f, &upgrade, T), Ok(upgrade.id));
        assert_eq!(reader.authority, Some(hex(&k2)));
        assert_eq!(reader.grant(T).role_of(&f.owner), Some(MemberRole::Owner));
    }

    #[test]
    fn after_none_a_creator_list_that_names_no_key_or_is_not_newer_does_not_count() {
        let (f, x) = with_creator();
        let (k1, k2) = (Keys::generate(), Keys::generate());
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        for event in [
            f.handoff(&x, T - 90, Some(&hex(&k1))),
            f.handoff(&k1, T - 60, Some("none")),
        ] {
            observed_id(&mut reader, &f, &event, T).expect("chain");
        }
        let before = reader.clone();
        let k2_hex = hex(&k2);
        for (created_at, next, expected) in [
            (T - 30, None, ListRejection::NotAnUpgrade),
            (T - 30, Some("none"), ListRejection::NotAnUpgrade),
            (T - 70, Some(k2_hex.as_str()), ListRejection::NotNewer),
        ] {
            let event = f.handoff(&x, created_at, next);
            assert_eq!(
                reader.observe(&event, &f.channel(), T).map(|l| l.id),
                Err(expected),
                "{created_at} {next:?}"
            );
        }
        assert_eq!(reader, before);
        // Another key's list is still not the creator's upgrade.
        let other = f.handoff(&k2, T - 30, Some(&hex(&k2)));
        assert_eq!(
            reader.observe(&other, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::Malformed(MalformedList::WrongSigner))
        );
    }

    #[test]
    fn example_23_creator_upgrade_is_set_aside_until_the_live_chain_ends() {
        let (f, x) = with_creator();
        let (k1, k2) = (Keys::generate(), Keys::generate());
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        for event in [
            f.handoff(&x, T - 90, Some(&hex(&k1))),
            f.handoff(&k1, T - 60, None),
        ] {
            observed_id(&mut reader, &f, &event, T).expect("chain");
        }
        let before = reader.clone();
        let upgrade = f.handoff(&x, T - 30, Some(&hex(&k2)));
        for _ in 0..2 {
            assert_eq!(
                reader.observe(&upgrade, &f.channel(), T).map(|l| l.id),
                Err(ListRejection::SetAside),
                "forever if K1 never hands off"
            );
        }
        assert_eq!(reader, before);

        // K1 hands off to none; the set-aside upgrade is older than that
        // list, so it no longer counts, but a newer one does.
        let end = f.handoff(&k1, T - 20, Some("none"));
        observed_id(&mut reader, &f, &end, T).expect("none");
        assert_eq!(
            reader.observe(&upgrade, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::NotNewer)
        );
        let again = f.handoff(&x, T - 10, Some(&hex(&k2)));
        assert_eq!(observed_id(&mut reader, &f, &again, T), Ok(again.id));
        assert_eq!(reader.authority, Some(hex(&k2)));
    }

    #[test]
    fn a_set_aside_upgrade_is_checked_again_once_the_chain_ends_if_newer() {
        let (f, x) = with_creator();
        let (k1, k2) = (Keys::generate(), Keys::generate());
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        for event in [
            f.handoff(&x, T - 90, Some(&hex(&k1))),
            f.handoff(&k1, T - 60, None),
        ] {
            observed_id(&mut reader, &f, &event, T).expect("chain");
        }
        let upgrade = f.handoff(&x, T - 5, Some(&hex(&k2)));
        assert_eq!(
            reader.observe(&upgrade, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::SetAside)
        );
        let end = f.handoff(&k1, T - 20, Some("none"));
        observed_id(&mut reader, &f, &end, T).expect("none");
        assert_eq!(observed_id(&mut reader, &f, &upgrade, T), Ok(upgrade.id));
        assert_eq!(reader.authority, Some(hex(&k2)));
    }

    #[test]
    fn a_creator_list_that_is_no_upgrade_while_another_authority_holds_is_malformed() {
        let (f, x) = with_creator();
        let k = Keys::generate();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        observed_id(&mut reader, &f, &f.handoff(&x, T - 90, Some(&hex(&k))), T).expect("upgrade");
        for next in [None, Some("none")] {
            let event = f.handoff(&x, T - 30, next);
            assert_eq!(
                reader.observe(&event, &f.channel(), T).map(|l| l.id),
                Err(ListRejection::Malformed(MalformedList::WrongSigner)),
                "{next:?}"
            );
        }
        // A creator list that is malformed in itself is never set aside.
        let no_owner = sign(
            &x,
            T - 30,
            with_tag(
                f.tags()
                    .into_iter()
                    .filter(|tag| tag.get(3).map(String::as_str) != Some("owner"))
                    .collect(),
                &[MEMBERSHIP_AUTHORITY_TAG, &hex(&Keys::generate())],
            ),
        );
        assert_eq!(
            reader.observe(&no_owner, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::Malformed(MalformedList::NoOwner))
        );
    }

    #[test]
    fn example_24_newest_of_two_creator_upgrades_becomes_held() {
        let (f, x) = with_creator();
        let (k1, k2) = (Keys::generate(), Keys::generate());
        // Example 24 has the reader see both lists together, so it takes
        // the newer: here the newer is offered first.
        let older = f.handoff(&x, T - 120, Some(&hex(&k1)));
        let newer = f.handoff(&x, T - 60, Some(&hex(&k2)));
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        assert_eq!(observed_id(&mut reader, &f, &newer, T), Ok(newer.id));
        assert_eq!(reader.authority, Some(hex(&k2)));
        // The older upgrade, offered after, isn't newer than H, so it can
        // never count and isn't kept to retry (not set aside).
        assert_eq!(
            reader.observe(&older, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::NotNewer)
        );
        assert_eq!(reader.authority, Some(hex(&k2)));
    }

    #[test]
    fn a_creator_upgrade_after_an_adopted_upgrade_is_set_aside() {
        // Seen one at a time, `K1` comes first and example 23 applies:
        // step 0 applies only while the reader has no H, so once the older
        // upgrade is held, `K1` holds the channel and the newer upgrade is
        // set aside. (Example 24 is for a reader that sees both together.)
        let (f, x) = with_creator();
        let (k1, k2) = (Keys::generate(), Keys::generate());
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        observed_id(&mut reader, &f, &f.handoff(&x, T - 120, Some(&hex(&k1))), T).expect("K1");
        let newer = f.handoff(&x, T - 60, Some(&hex(&k2)));
        assert_eq!(
            reader.observe(&newer, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::SetAside)
        );
        assert_eq!(reader.authority, Some(hex(&k1)));
    }

    #[test]
    fn a_creator_pin_the_channel_pin_contradicts_refuses_every_list() {
        let (f, x) = with_creator();
        let k = Keys::generate();
        let other = Keys::generate().public_key();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        let before = reader.clone();
        let channel = ChannelPin {
            creator: Some(&other),
            ..f.channel()
        };
        let upgrade = f.handoff(&x, T - 60, Some(&hex(&k)));
        assert_eq!(
            reader.observe(&upgrade, &channel, T).map(|l| l.id),
            Err(ListRejection::CreatorMismatch)
        );
        assert_eq!(reader, before);
        // The same creator named in both places is fine.
        let x_pk = x.public_key();
        let channel = ChannelPin {
            creator: Some(&x_pk),
            ..f.channel()
        };
        assert_eq!(
            reader.observe(&upgrade, &channel, T).map(|l| l.id),
            Ok(upgrade.id)
        );
    }

    #[test]
    fn example_25_creator_that_named_itself_is_the_authority() {
        let (f, x) = with_creator();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        let upgrade = f.handoff(&x, T - 60, Some(&hex(&x)));
        assert_eq!(observed_id(&mut reader, &f, &upgrade, T), Ok(upgrade.id));
        assert_eq!(reader.authority, Some(hex(&x)));
        // A creator that is the authority names itself on every list it signs.
        let next = f.handoff(&x, T - 30, Some(&hex(&x)));
        assert_eq!(observed_id(&mut reader, &f, &next, T), Ok(next.id));
        assert_eq!(reader.authority, Some(hex(&x)));
        assert_eq!(reader.grant(T).role_of(&f.owner), Some(MemberRole::Owner));
        // That rule binds the authority, not the reader: an untagged list
        // from it still counts and changes nothing.
        let untagged = f.handoff(&x, T - 20, None);
        assert_eq!(observed_id(&mut reader, &f, &untagged, T), Ok(untagged.id));
        assert_eq!(reader.authority, Some(hex(&x)));
    }

    #[test]
    fn example_26_creator_as_authority_hands_the_channel_off() {
        let (f, x) = with_creator();
        let k2 = Keys::generate();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        observed_id(&mut reader, &f, &f.handoff(&x, T - 60, Some(&hex(&x))), T).expect("upgrade");
        let handoff = f.handoff(&x, T - 30, Some(&hex(&k2)));
        assert_eq!(observed_id(&mut reader, &f, &handoff, T), Ok(handoff.id));
        assert_eq!(reader.authority, Some(hex(&k2)));
        assert_eq!(reader.grant(T).role_of(&f.owner), Some(MemberRole::Owner));
        // Now `K2` holds the channel, so the creator's next list waits.
        let next = f.handoff(&x, T - 10, Some(&hex(&x)));
        assert_eq!(
            reader.observe(&next, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::SetAside)
        );
    }

    #[test]
    fn creator_as_authority_can_hand_to_none_and_upgrade_again() {
        let (f, x) = with_creator();
        let k = Keys::generate();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        for event in [
            f.handoff(&x, T - 90, Some(&hex(&x))),
            f.handoff(&x, T - 60, Some("none")),
        ] {
            observed_id(&mut reader, &f, &event, T).expect("chain");
        }
        assert_eq!(reader.authority, None);
        let upgrade = f.handoff(&x, T - 30, Some(&hex(&k)));
        assert_eq!(observed_id(&mut reader, &f, &upgrade, T), Ok(upgrade.id));
        assert_eq!(reader.authority, Some(hex(&k)));
    }

    #[test]
    fn a_creator_pinned_reader_needs_p_to_be_the_creator() {
        let (f, x) = with_creator();
        let k = Keys::generate();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        let tags = with_tag(
            without(f.tags(), "P"),
            &["P", &Keys::generate().public_key().to_hex()],
        );
        let wrong_p = sign(
            &x,
            T - 60,
            with_tag(tags, &[MEMBERSHIP_AUTHORITY_TAG, &hex(&k)]),
        );
        assert_eq!(
            reader.observe(&wrong_p, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::Malformed(MalformedList::Creator))
        );
    }

    #[test]
    fn a_tag_naming_the_current_authority_changes_nothing() {
        let f = Fixture::new();
        let mut reader = authority_reader(&f);
        let before = reader.authority.clone();
        let same = f.handoff(&f.authority, T - 30, Some(&hex(&f.authority)));
        assert_eq!(observed_id(&mut reader, &f, &same, T), Ok(same.id));
        assert_eq!(reader.authority, before);
        let next = f.handoff(&f.authority, T - 20, None);
        assert_eq!(observed_id(&mut reader, &f, &next, T), Ok(next.id));
    }

    #[test]
    fn a_later_handoff_can_name_the_outgoing_authority_again() {
        let f = Fixture::new();
        let b = Keys::generate();
        let mut reader = authority_reader(&f);
        for event in [
            f.handoff(&f.authority, T - 50, Some(&hex(&b))),
            f.handoff(&b, T - 40, Some(&hex(&f.authority))),
        ] {
            observed_id(&mut reader, &f, &event, T).expect("handoff");
        }
        assert_eq!(reader.authority, Some(hex(&f.authority)));
        let back = f.list(T - 30, f.tags());
        assert_eq!(observed_id(&mut reader, &f, &back, T), Ok(back.id));
    }

    #[test]
    fn rejected_lists_never_move_the_pin() {
        let f = Fixture::new();
        let b = Keys::generate();
        let mut reader = authority_reader(&f);
        let before = reader.clone();
        let named = |created_at, tags: Vec<Vec<String>>| {
            sign(
                &f.authority,
                created_at,
                with_tag(tags, &[MEMBERSHIP_AUTHORITY_TAG, &hex(&b)]),
            )
        };
        let events = [
            // From the future.
            (named(T + 3600, f.tags()), ListRejection::FromFuture),
            // Not newer than H.
            (named(T - 120, f.tags()), ListRejection::NotNewer),
            // Malformed: no owner.
            (
                named(
                    T - 30,
                    f.tags()
                        .into_iter()
                        .filter(|tag| tag.get(3).map(String::as_str) != Some("owner"))
                        .collect(),
                ),
                ListRejection::Malformed(MalformedList::NoOwner),
            ),
        ];
        for (event, expected) in events {
            assert_eq!(
                reader.observe(&event, &f.channel(), T).map(|l| l.id),
                Err(expected)
            );
            assert_eq!(reader, before);
        }
        // A forged signature on a handoff doesn't move it either.
        let mut forged = named(T - 30, f.tags());
        forged.sig = f.list(T - 31, f.tags()).sig;
        assert_eq!(
            reader.observe(&forged, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::Malformed(MalformedList::BadSignature))
        );
        assert_eq!(reader, before);
    }

    #[test]
    fn a_relay_pins_the_authority_it_recorded() {
        let f = Fixture::new();
        let b = Keys::generate();
        let handoff = f.handoff(&f.authority, T - 30, Some(&hex(&b)));
        let list = accept(&handoff, &f.pin(), None, T).expect("accepted");
        assert_eq!(list.next_authority, Some(NextAuthority::Key(hex(&b))));
        // With `B` recorded, the relay judges `A`'s next list by `B`'s pin.
        let b_pk = b.public_key();
        let pin = ListPin {
            authority: &b_pk,
            ..f.pin()
        };
        let late = f.list(T - 10, f.tags());
        assert_eq!(
            accept(&late, &pin, Some(&list.head()), T),
            Err(ListRejection::Malformed(MalformedList::WrongSigner))
        );
        let next = f.handoff(&b, T - 10, None);
        assert!(accept(&next, &pin, Some(&list.head()), T).is_ok());
    }

    #[test]
    fn next_authority_is_a_key_none_or_absent() {
        let f = Fixture::new();
        let key = Keys::generate().public_key().to_hex();
        for (value, expected) in [
            (None, None),
            (Some("none"), Some(NextAuthority::Relay)),
            (Some(key.as_str()), Some(NextAuthority::Key(key.clone()))),
        ] {
            let event = f.handoff(&f.authority, T, value);
            assert_eq!(
                parse_list(&event, &f.pin()).map(|list| list.next_authority),
                Ok(expected),
                "{value:?}"
            );
        }
    }

    #[test]
    fn membership_authority_tag_must_be_one_two_element_key_or_none() {
        let f = Fixture::new();
        let key = Keys::generate().public_key().to_hex();
        let other = Keys::generate().public_key().to_hex();
        let tag =
            |parts: &[&str]| -> Vec<String> { parts.iter().map(|p| (*p).to_owned()).collect() };
        let name = MEMBERSHIP_AUTHORITY_TAG;
        let long = format!("{key}0");
        let not_hex = format!("g{}", &key[1..]);
        let bad: Vec<(&str, Vec<Vec<String>>)> = vec![
            (
                "two tags, two keys",
                vec![tag(&[name, &key]), tag(&[name, &other])],
            ),
            (
                "two tags, same key",
                vec![tag(&[name, &key]), tag(&[name, &key])],
            ),
            (
                "two tags, key and none",
                vec![tag(&[name, &key]), tag(&[name, "none"])],
            ),
            (
                "two tags, both none",
                vec![tag(&[name, "none"]), tag(&[name, "none"])],
            ),
            ("three elements", vec![tag(&[name, &key, ""])]),
            ("three elements, extra", vec![tag(&[name, &key, "extra"])]),
            ("none with three elements", vec![tag(&[name, "none", ""])]),
            ("uppercase hex", vec![tag(&[name, &key.to_uppercase()])]),
            ("short key", vec![tag(&[name, &key[..63]])]),
            ("long key", vec![tag(&[name, &long])]),
            ("not hex", vec![tag(&[name, &not_hex])]),
            ("empty value", vec![tag(&[name, ""])]),
            ("no value", vec![tag(&[name])]),
            ("None", vec![tag(&[name, "None"])]),
            ("NONE", vec![tag(&[name, "NONE"])]),
            ("padded none", vec![tag(&[name, " none"])]),
        ];
        for (case, extra) in bad {
            let tags = extra.into_iter().fold(f.tags(), |mut tags, tag| {
                tags.push(tag);
                tags
            });
            assert_eq!(
                parse_list(&f.list(T, tags), &f.pin()),
                Err(MalformedList::NextAuthority),
                "{case}"
            );
        }
    }

    #[test]
    fn a_malformed_membership_authority_tag_keeps_the_list_from_becoming_held() {
        let (f, x) = with_creator();
        let mut reader = Reader::pinned_to_creator(&x.public_key());
        let key = hex(&Keys::generate());
        let event = sign(
            &x,
            T - 60,
            with_tag(f.tags(), &[MEMBERSHIP_AUTHORITY_TAG, &key.to_uppercase()]),
        );
        assert_eq!(
            reader.observe(&event, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::Malformed(MalformedList::NextAuthority))
        );
        assert_eq!(reader.held, None);
        assert_eq!(reader.authority, None);

        let mut reader = authority_reader(&f);
        let before = reader.clone();
        let event = f.handoff(&f.authority, T - 30, Some("None"));
        assert_eq!(
            reader.observe(&event, &f.channel(), T).map(|l| l.id),
            Err(ListRejection::Malformed(MalformedList::NextAuthority))
        );
        assert_eq!(reader, before);
    }

    #[test]
    fn is_newer_follows_nip01_ordering() {
        let head = |created_at, byte| ListHead {
            created_at,
            id: EventId::from_byte_array([byte; 32]),
        };
        assert!(head(2, 0x0b).is_newer_than(&head(1, 0x0a)));
        assert!(!head(1, 0x0a).is_newer_than(&head(2, 0x0b)));
        assert!(head(1, 0x0a).is_newer_than(&head(1, 0x0b)));
        assert!(!head(1, 0x0b).is_newer_than(&head(1, 0x0a)));
        assert!(!head(1, 0x0a).is_newer_than(&head(1, 0x0a)));
    }

    #[test]
    fn future_skew_is_ten_minutes_inclusive() {
        assert!(!is_from_future(T + MAX_FUTURE_SKEW_SECS, T));
        assert!(is_from_future(T + MAX_FUTURE_SKEW_SECS + 1, T));
        assert!(!is_from_future(u64::MAX, u64::MAX));
    }
}
