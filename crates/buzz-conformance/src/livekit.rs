//! Huddle authority traces, replayed against `docs/spec/LiveKitHuddle.tla`.
//!
//! One trace is one huddle across many requests, because the races the model
//! covers (a join racing a removal, a refreshed token, a webhook) span
//! requests (`docs/livekit-huddles.md`, §Trace and conformance). The relay
//! emits one [`HuddleStep`] per authority effect of its `livekit` module.
//!
//! Independence: this module re-derives the grant table and parses room names
//! and identities itself. It does not use `buzz-huddle-gate`, so a defect in
//! the relay's `decide` or naming cannot hide from it.
//!
//! The checker rejects a trace where:
//! - a step's room is not in the trace's community and huddle, or does not
//!   parse, or a side room's name does not name the agent the step carries;
//! - a `mint` or `sweep` verdict differs from the grant table on the step's
//!   own decision inputs (MintAuthorized, CommunitySeparation,
//!   SidePublishOwnerOnly, AgentDeafInMain);
//! - a `mint` names no request, or one request mints the same room twice.
//!   One request may mint several rooms (`side_rooms` returns one grant per
//!   agent). This cannot show what caused a mint: that a webhook never mints
//!   is the emitter's obligation (every mint carries the NIP-98 event id of
//!   the request it answers) and the model's, not something a trace proves;
//! - a `webhook` names an identity never minted for that room;
//! - a `sweep` with `valid = false` has no later `remove` of that seat;
//! - a `remove`'s `revoke_ts_s` is not Unix seconds within 60 s of the step.
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Schema version of [`HuddleStep`].
pub const HUDDLE_SCHEMA_VERSION: u32 = 1;

/// LiveKit's tolerance for `revoke_token_ts` (`roomservice.go:256-262`).
pub const REVOKE_SKEW_S: u64 = 60;

/// What the relay knew about one admission when it decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Party {
    /// Pubkey, 64 lowercase hex.
    pub key: String,
    /// Admission, 32 lowercase hex.
    pub admission: String,
    /// The community the admission was granted in.
    pub community: Uuid,
    /// The verified NIP-OA owner, for an agent.
    pub owner: Option<String>,
    /// Every Buzz rule for this huddle held.
    pub authorized: bool,
}

/// The inputs `decide` was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// The seat's admission.
    pub party: Party,
    /// For a side room, the agent admission it belongs to.
    pub agent: Option<Party>,
}

/// Track sources a seat may publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sources {
    /// Nothing.
    None,
    /// Microphone only.
    Mic,
    /// Microphone, camera and screen share.
    MicCameraScreen,
}

/// The grants a token carries beyond the fixed ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// `canPublishSources`.
    pub publish: Sources,
    /// `canSubscribe`.
    pub subscribe: bool,
}

/// One authority effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HuddleAction {
    /// The relay minted a token for `room`.
    Mint {
        /// The NIP-98 event id of the request that asked.
        request: String,
        /// The exact room name in the token.
        room: String,
        /// The token's grants.
        grant: Grant,
        /// What `decide` was given.
        decision: Decision,
    },
    /// The relay refused a seat.
    Refuse {
        /// The room asked for.
        room: String,
        /// What `decide` was given.
        decision: Decision,
    },
    /// The sweep judged one LiveKit participant.
    Sweep {
        /// The participant's identity.
        identity: String,
        /// Its room.
        room: String,
        /// The verdict.
        valid: bool,
        /// What `decide` was given.
        decision: Decision,
    },
    /// `RemoveParticipant` with `revoke_token_ts`.
    Remove {
        /// The participant's identity.
        identity: String,
        /// Its room.
        room: String,
        /// The cutoff sent to LiveKit.
        revoke_ts_s: u64,
    },
    /// A verified LiveKit webhook arrived.
    Webhook {
        /// The LiveKit event name, e.g. `participant_joined`.
        event: String,
        /// The participant's identity.
        identity: String,
        /// Its room.
        room: String,
    },
}

/// One step of a huddle trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HuddleStep {
    /// [`HUDDLE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Relay clock, Unix seconds.
    pub at_s: u64,
    /// The huddle's community, from the request host or the room name.
    pub community: Uuid,
    /// The huddle (channel) id.
    pub huddle: Uuid,
    /// The effect.
    pub action: HuddleAction,
}

/// Why a trace was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("step {step}: {detail}")]
pub struct HuddleError {
    /// 0-based index of the offending step, or the trace length for a
    /// violation found at the end.
    pub step: usize,
    /// What was wrong.
    pub detail: String,
}

/// A parsed room: `None` agent is the main room.
type Agent = Option<(String, String)>;

fn hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn ident(key: &str, admission: &str) -> String {
    format!("{key}:{admission}")
}

fn parse_ident(s: &str) -> Option<(String, String)> {
    let (k, a) = s.split_once(':')?;
    (hex(k, 64) && hex(a, 32)).then(|| (k.into(), a.into()))
}

fn parse_room(prefix: &str, s: &str) -> Option<(Uuid, Uuid, Agent)> {
    let f: Vec<&str> = s.split(':').collect();
    let canon = |u: &str| {
        Uuid::parse_str(u)
            .ok()
            .filter(|v| v.hyphenated().to_string() == u)
    };
    let (c, h) = match f.as_slice() {
        [p, c, h] | [p, c, h, "agent", _, _] if *p == prefix => (canon(c)?, canon(h)?),
        _ => return None,
    };
    let agent = match f.as_slice() {
        [_, _, _] => None,
        [.., k, a] => Some(parse_ident(&format!("{k}:{a}"))?),
        _ => return None,
    };
    Some((c, h, agent))
}

/// The contract's grant table (`docs/livekit-huddles.md` §Grants).
pub fn table(d: &Decision, room_community: Uuid, side: bool) -> Option<Grant> {
    let p = &d.party;
    if !p.authorized || p.community != room_community {
        return None;
    }
    if !side {
        return Some(match p.owner {
            Some(_) => Grant {
                publish: Sources::Mic,
                subscribe: false,
            },
            None => Grant {
                publish: Sources::MicCameraScreen,
                subscribe: true,
            },
        });
    }
    let a = d.agent.as_ref()?;
    if !a.authorized || a.owner.is_none() || a.community != room_community {
        None
    } else if p.key == a.key && p.admission == a.admission {
        Some(Grant {
            publish: Sources::None,
            subscribe: true,
        })
    } else if p.owner.is_none() && a.owner.as_deref() == Some(p.key.as_str()) {
        Some(Grant {
            publish: Sources::Mic,
            subscribe: false,
        })
    } else {
        None
    }
}

/// Replay one huddle's trace. `prefix` is the relay's room prefix.
pub fn check_huddle(prefix: &str, trace: &[HuddleStep]) -> Result<(), HuddleError> {
    let first = trace.first().ok_or(HuddleError {
        step: 0,
        detail: "empty trace".into(),
    })?;
    let (community, huddle) = (first.community, first.huddle);
    let mut minted: HashSet<(String, String)> = HashSet::new();
    let mut requests: HashSet<(String, String)> = HashSet::new();
    let mut owed: HashMap<(String, String), usize> = HashMap::new();

    for (i, s) in trace.iter().enumerate() {
        let fail = |detail: String| HuddleError { step: i, detail };
        if s.schema_version != HUDDLE_SCHEMA_VERSION {
            return Err(fail(format!("schema {}", s.schema_version)));
        }
        if (s.community, s.huddle) != (community, huddle) {
            return Err(fail("step from another community or huddle".into()));
        }
        let room = match &s.action {
            HuddleAction::Mint { room, .. }
            | HuddleAction::Refuse { room, .. }
            | HuddleAction::Sweep { room, .. }
            | HuddleAction::Remove { room, .. }
            | HuddleAction::Webhook { room, .. } => room,
        };
        let (rc, rh, agent) = parse_room(prefix, room)
            .ok_or_else(|| fail(format!("room {room:?} does not parse")))?;
        if (rc, rh) != (community, huddle) {
            return Err(fail(format!(
                "room {room:?} is outside this huddle's community"
            )));
        }
        let judge = |d: &Decision| -> Result<Option<Grant>, HuddleError> {
            let named = d
                .agent
                .as_ref()
                .map(|a| (a.key.clone(), a.admission.clone()));
            if named != agent {
                return Err(fail(
                    "decision's agent is not the one the room names".into(),
                ));
            }
            Ok(table(d, rc, agent.is_some()))
        };
        match &s.action {
            HuddleAction::Mint {
                request,
                room,
                grant,
                decision,
            } => {
                if !hex(request, 64) || !requests.insert((request.clone(), room.clone())) {
                    return Err(fail(format!(
                        "mint without a request of its own ({request:?})"
                    )));
                }
                if judge(decision)? != Some(*grant) {
                    return Err(fail(format!(
                        "minted {grant:?}, table says {:?}",
                        judge(decision)?
                    )));
                }
                let p = &decision.party;
                minted.insert((ident(&p.key, &p.admission), room.clone()));
            }
            HuddleAction::Refuse { decision, .. } => {
                if let Some(g) = judge(decision)? {
                    return Err(fail(format!("refused a seat the table grants: {g:?}")));
                }
            }
            HuddleAction::Sweep {
                identity,
                room,
                valid,
                decision,
            } => {
                let p = &decision.party;
                if *identity != ident(&p.key, &p.admission) {
                    return Err(fail("sweep judged a different identity".into()));
                }
                if *valid != judge(decision)?.is_some() {
                    return Err(fail(format!("sweep said valid = {valid}, table disagrees")));
                }
                if !valid {
                    owed.entry((identity.clone(), room.clone())).or_insert(i);
                }
            }
            HuddleAction::Remove {
                identity,
                room,
                revoke_ts_s,
            } => {
                if revoke_ts_s.abs_diff(s.at_s) > REVOKE_SKEW_S {
                    return Err(fail(format!(
                        "revoke_ts_s {revoke_ts_s} is not seconds near {}",
                        s.at_s
                    )));
                }
                owed.remove(&(identity.clone(), room.clone()));
            }
            HuddleAction::Webhook { identity, room, .. } => {
                if !minted.contains(&(identity.clone(), room.clone())) {
                    return Err(fail(format!(
                        "webhook for {identity} in a room it was never minted"
                    )));
                }
            }
        }
    }
    match owed.values().min() {
        Some(&i) => Err(HuddleError {
            step: i,
            detail: "invalid seat never removed".into(),
        }),
        None => Ok(()),
    }
}
