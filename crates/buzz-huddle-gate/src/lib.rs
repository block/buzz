//! Who may hold which seat in a huddle, as one pure function that Cargo runs
//! and Verus checks.
//!
//! `decide` is the relay's whole huddle policy (`docs/livekit-huddles.md`,
//! §Authority). The relay calls it to mint a token and the sweep calls it again
//! for every LiveKit participant. Its `ensures` states the safety properties of
//! `docs/spec/LiveKitHuddle.tla` directly (`MintAuthorized`,
//! `CommunitySeparation`, `SidePublishOwnerOnly`, `AgentDeafInMain`) and pins
//! the grant to the contract's table, both ways, so `decide` can neither admit
//! what the table forbids nor refuse what it allows.
//!
//! Cargo compiles the bodies inside `verus!` with the proofs erased;
//! `scripts/verify-huddle-gate.sh` checks the same bodies with them present.
//!
//! The caller resolves every fact from Buzz state at the decision. The room
//! comes from the request host and path, or, for the sweep, from the room
//! name alone; never from the client. There is no empty room: every `Room`
//! names its community and huddle, which is what keeps a token from joining
//! a room of the holder's choosing (`pkg/service/utils.go:383-389`) and from
//! skipping revocation (`pkg/service/auth.go:114`).

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

use vstd::prelude::*;

mod names;
pub use names::{identity, parse_identity, parse_room, room_name, Name, Parsed};

verus! {

/// A Nostr public key, as four big-endian words.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Structural)]
pub struct Key(pub u64, pub u64, pub u64, pub u64);

/// One admission and what Buzz says about its key now.
#[derive(Clone, Copy, Debug)]
pub struct Party {
    pub key: Key,
    /// The admission id, 128 random bits.
    pub admission: u128,
    /// The community the admission was granted in.
    pub community: u128,
    /// The verified NIP-OA owner, for an agent.
    pub owner: Option<Key>,
    /// Every Buzz rule for this huddle holds now: relay membership, no ban,
    /// channel and parent write role, not archived, the admission's deadline
    /// unpassed, no NIP-FI deny, and for an agent its owner's own authority.
    pub authorized: bool,
    /// An active community timeout for the holder or their delegated owner.
    pub timed_out: bool,
}

/// A room. `Side` is the side room of the agent admission `agent`, named in
/// the agent's main room.
#[derive(Clone, Copy, Debug)]
pub enum Room {
    Main { community: u128, huddle: u128 },
    Side { community: u128, huddle: u128, agent: Party },
}

/// Track sources a seat may publish.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Structural)]
pub enum Sources { None, Mic }

/// The grants that vary by seat. Every token also sets `roomJoin = true` and
/// `canPublishData = canUpdateOwnMetadata = false`, and names exactly the
/// room it was decided for.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Structural)]
pub struct Grant { pub publish: Sources, pub subscribe: bool }

pub open spec fn is_agent(p: Party) -> bool { p.owner is Some }

pub open spec fn same_seat(p: Party, q: Party) -> bool {
    p.key == q.key && p.admission == q.admission && p.community == q.community
}

pub open spec fn community_of(r: Room) -> u128 {
    match r { Room::Main { community, .. } => community, Room::Side { community, .. } => community }
}

// ---------------------------------------------------------------------------
// The contract's grant table (docs/livekit-huddles.md §Grants, §Authority),
// stated without the evaluator.
// ---------------------------------------------------------------------------

pub open spec fn table(p: Party, r: Room) -> Option<Grant> {
    let publish = if p.timed_out { Sources::None } else { Sources::Mic };
    if !p.authorized || p.community != community_of(r) {
        None
    } else {
        match r {
            Room::Main { .. } => Some(Grant { publish, subscribe: !is_agent(p) }),
            Room::Side { agent: a, .. } =>
                if !a.authorized || !is_agent(a) || a.community != community_of(r) {
                    None
                } else if same_seat(p, a) {
                    Some(Grant { publish: Sources::None, subscribe: true })
                } else if !is_agent(p) && a.owner == Some(p.key) {
                    Some(Grant { publish, subscribe: false })
                } else {
                    None
                },
        }
    }
}

// ---------------------------------------------------------------------------
// The model's safety properties, per decision (LiveKitHuddle.tla).
// ---------------------------------------------------------------------------

/// `MintAuthorized`: a seat only for a key with authority where the room is,
/// and in a side room only while the agent admission has it too.
pub open spec fn mint_authorized(p: Party, r: Room, out: Option<Grant>) -> bool {
    out is Some ==> p.authorized && match r {
        Room::Side { agent: a, .. } => a.authorized,
        _ => true,
    }
}

/// `CommunitySeparation`: every seat in a room was admitted in the room's
/// community, so two seats in one room share it. A side room's agent too.
pub open spec fn community_separation(p: Party, r: Room, out: Option<Grant>) -> bool {
    out is Some ==> p.community == community_of(r) && match r {
        Room::Side { agent: a, .. } => a.community == community_of(r),
        _ => true,
    }
}

/// `SidePublishOwnerOnly`: in an agent's side room only a human who is the
/// agent's owner may publish, so the agent hears its owner and no one else.
pub open spec fn side_publish_owner_only(p: Party, r: Room, out: Option<Grant>) -> bool {
    match (r, out) {
        (Room::Side { agent: a, .. }, Some(g)) =>
            g.publish != Sources::None ==> !is_agent(p) && is_agent(a) && a.owner == Some(p.key),
        _ => true,
    }
}

/// `AgentDeafInMain`: an agent never subscribes in a main room.
pub open spec fn agent_deaf_in_main(p: Party, r: Room, out: Option<Grant>) -> bool {
    match (r, out) {
        (Room::Main { .. }, Some(g)) => is_agent(p) ==> !g.subscribe,
        _ => true,
    }
}

fn owned_by(a: &Party, k: Key) -> (out: bool)
    ensures out == (a.owner == Some(k)),
{
    match a.owner { Some(o) => o == k, None => false }
}

/// The seat `p` may hold in room `r`, or `None`.
pub fn decide(p: &Party, r: &Room) -> (out: Option<Grant>)
    ensures
        out == table(*p, *r),
        mint_authorized(*p, *r, out),
        community_separation(*p, *r, out),
        side_publish_owner_only(*p, *r, out),
        agent_deaf_in_main(*p, *r, out),
        match out {
            Some(grant) => p.timed_out ==> grant.publish == Sources::None,
            None => true,
        },
{
    let agent = p.owner.is_some();
    let publish = if p.timed_out { Sources::None } else { Sources::Mic };
    match r {
        Room::Main { community, .. } => {
            if !p.authorized || p.community != *community { return None; }
            Some(Grant { publish, subscribe: !agent })
        }
        Room::Side { community, agent: a, .. } => {
            if !p.authorized || !a.authorized || a.owner.is_none()
                || p.community != *community || a.community != *community {
                return None;
            }
            if p.key == a.key && p.admission == a.admission {
                Some(Grant { publish: Sources::None, subscribe: true })
            } else if !agent && owned_by(a, p.key) {
                Some(Grant { publish, subscribe: false })
            } else {
                None
            }
        }
    }
}

} // verus!

#[cfg(test)]
mod tests;
