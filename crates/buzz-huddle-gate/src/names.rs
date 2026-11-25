//! Room names and identities (docs/livekit-huddles.md §Names).
//!
//! The sweep re-derives every participant's validity from its identity and
//! room name alone, so parsing is exact: one canonical spelling per value,
//! lowercase, fixed lengths. A name that does not parse is invalid, and a
//! room outside `prefix` is not ours.
use crate::Key;

/// A parsed room name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Name {
    Main {
        community: u128,
        huddle: u128,
    },
    /// The side room of agent admission `(agent, admission)`.
    Side {
        community: u128,
        huddle: u128,
        agent: Key,
        admission: u128,
    },
}

fn uuid(u: u128) -> String {
    let h = format!("{u:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

fn key_hex(k: Key) -> String {
    format!("{:016x}{:016x}{:016x}{:016x}", k.0, k.1, k.2, k.3)
}

/// `<pubkey hex>:<admission>`.
pub fn identity(key: Key, admission: u128) -> String {
    format!("{}:{admission:032x}", key_hex(key))
}

/// `<prefix>:<community>:<huddle>`, then `:agent:<agent identity>` for a side room.
pub fn room_name(prefix: &str, name: Name) -> String {
    match name {
        Name::Main { community, huddle } => {
            format!("{prefix}:{}:{}", uuid(community), uuid(huddle))
        }
        Name::Side {
            community,
            huddle,
            agent,
            admission,
        } => format!(
            "{}:agent:{}",
            room_name(prefix, Name::Main { community, huddle }),
            identity(agent, admission)
        ),
    }
}

fn hex(s: &str, len: usize) -> Option<u128> {
    (s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| u128::from_str_radix(s, 16).ok())
        .flatten()
}

fn parse_uuid(s: &str) -> Option<u128> {
    let b = s.as_bytes();
    if b.len() != 36 || [8, 13, 18, 23].iter().any(|&i| b[i] != b'-') {
        return None;
    }
    let u = hex(&s.replace('-', ""), 32)?;
    (uuid(u) == s).then_some(u)
}

/// The inverse of [`identity`].
pub fn parse_identity(s: &str) -> Option<(Key, u128)> {
    let (k, a) = s.split_once(':')?;
    let w = |i: usize| hex(k.get(i * 16..i * 16 + 16)?, 16).map(|v| v as u64);
    (k.len() == 64).then_some(())?;
    Some((Key(w(0)?, w(1)?, w(2)?, w(3)?), hex(a, 32)?))
}

/// The inverse of [`room_name`] for rooms under `prefix`; `None` for anything
/// else, including another relay's prefix.
pub fn parse_room(prefix: &str, s: &str) -> Option<Name> {
    if prefix.is_empty() || prefix.contains(':') {
        return None;
    }
    let rest = s.strip_prefix(prefix)?.strip_prefix(':')?;
    let mut parts = rest.splitn(4, ':');
    let community = parse_uuid(parts.next()?)?;
    let huddle = parse_uuid(parts.next()?)?;
    match (parts.next(), parts.next()) {
        (None, _) => Some(Name::Main { community, huddle }),
        (Some("agent"), Some(id)) => {
            let (agent, admission) = parse_identity(id)?;
            Some(Name::Side {
                community,
                huddle,
                agent,
                admission,
            })
        }
        _ => None,
    }
}
