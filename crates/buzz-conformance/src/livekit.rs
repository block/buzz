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
//! [`check_log`] replays the relay's whole trace (every huddle; each step's
//! scope is its room's name). It proves, strictly by the end of the trace:
//! - **every listed seat was judged**: each `pass` lists every room it read,
//!   each room gets exactly one `listing`, and each listed identity exactly
//!   one `keep`, `deny` or `unavailable` in that pass, and nothing unlisted;
//! - **kept ⇒ authorized for what it can do**: a `keep` carries the `decide`
//!   inputs and the live LiveKit permissions, and the grant table must cover
//!   them ([`covers`]); there is no other way to keep a seat;
//! - **deny or leave ⇒ a later successful `remove`**: a `leave` owes its main
//!   seat, its tombstones in the side rooms it saw, and every other seat its
//!   own side rooms list (the dependents);
//! - **every `remove` is owed** by a deny or leave it names, so a seat judged
//!   `unavailable` is not removed by that pass;
//! - **mints match the table** (MintAuthorized, CommunitySeparation,
//!   SidePublishOwnerOnly, AgentDeafInMain), name the room's own agent, and
//!   carry a NIP-98 request id. One request may mint several rooms
//!   (`side_rooms`), never one room twice;
//! - **renew records only valid seats; update applies only those**: a
//!   `renew` is the frozen decision (the caller's main seat and its side seats
//!   in its huddle, each judged as a `keep` is), and each `update` names a
//!   seat it recorded, at the decided deadline, at most once, possibly after
//!   that seat is denied;
//! - `revoke_ts_s` is Unix seconds
//!   within 60 s of its step.
//!
//! It does not prove that a deny was necessary, nor what caused a mint: that
//! a webhook never mints is the emitter's obligation (every mint carries the
//! id of the request it answers) and the model's. A failed `remove` emits
//! nothing and leaves its obligation open; an open obligation at the end of
//! the trace fails it.
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Schema version of [`HuddleStep`].
pub const HUDDLE_SCHEMA_VERSION: u32 = 3;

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

/// A seat's permissions as `ListParticipants` reports them: LiveKit's
/// `ParticipantPermission`, every field. The emitter builds it by exhaustive
/// destructuring, so a new protocol field cannot be narrowed away silently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wire {
    /// May subscribe.
    pub can_subscribe: bool,
    /// May publish.
    pub can_publish: bool,
    /// May send data packets.
    pub can_publish_data: bool,
    /// Raw `TrackSource` values. Empty with `can_publish` means ANY source
    /// (`GetCanPublishSource`, livekit/protocol `auth/grants.go:342`).
    pub can_publish_sources: Vec<i32>,
    /// Hidden from others.
    pub hidden: bool,
    /// Deprecated recorder flag.
    pub recorder: bool,
    /// May set its own metadata and attributes.
    pub can_update_metadata: bool,
    /// Deprecated agent flag.
    pub agent: bool,
    /// May subscribe to metrics.
    pub can_subscribe_metrics: bool,
    /// May manage an agent session.
    pub can_manage_agent_session: bool,
}

/// One seat a renewal decided to refresh, judged as a `keep` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Renewed {
    /// The room.
    pub room: String,
    /// The participant's identity.
    pub identity: String,
    /// What `decide` was given.
    pub decision: Decision,
    /// What LiveKit says the seat may do.
    pub seat: Wire,
    /// The absolute deadline decided for it.
    pub deadline_s: u64,
}

/// Why a seat may be removed, and the scope of a listing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// A sweep pass, by its id.
    Pass(String),
    /// An authenticated leave, by its NIP-98 request id.
    Leave(String),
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
    /// A sweep began: every non-foreign room `ListRooms` returned.
    Pass {
        /// Unique per pass.
        pass: String,
        /// The rooms, each owed one `listing`.
        rooms: Vec<String>,
    },
    /// `ListParticipants` for a room of a pass or a leave.
    Listing {
        /// The pass or leave that listed it.
        scope: Cause,
        /// The room.
        room: String,
        /// Every identity listed; `None` when the call failed.
        identities: Option<Vec<String>>,
    },
    /// The sweep kept a seat. The only way to keep one: it carries the
    /// `decide` inputs and the seat's live permissions.
    Keep {
        /// The pass.
        pass: String,
        /// The room.
        room: String,
        /// The participant's identity.
        identity: String,
        /// What `decide` was given.
        decision: Decision,
        /// What LiveKit says the seat may do.
        seat: Wire,
    },
    /// The sweep denied a seat, for any reason; the seat is owed a removal.
    Deny {
        /// The pass.
        pass: String,
        /// The room.
        room: String,
        /// The participant's identity, possibly malformed.
        identity: String,
    },
    /// Authority was unreadable; the seat stays and this pass may not remove it.
    Unavailable {
        /// The pass.
        pass: String,
        /// The room.
        room: String,
        /// The participant's identity, possibly malformed.
        identity: String,
    },
    /// An authenticated leave of one main admission, before its removals.
    Leave {
        /// The NIP-98 event id of the leave request.
        request: String,
        /// The main room.
        room: String,
        /// The leaving identity.
        identity: String,
        /// This huddle's side rooms `ListRooms` returned; `None` if it failed.
        rooms: Option<Vec<String>>,
    },
    /// A successful `RemoveParticipant` with `revoke_token_ts`. A failed
    /// one emits nothing.
    Remove {
        /// The deny or leave that owes it.
        cause: Cause,
        /// The room.
        room: String,
        /// The participant's identity.
        identity: String,
        /// The cutoff sent to LiveKit.
        revoke_ts_s: u64,
    },
    /// An authenticated renewal, as decided: the frozen set of seats it may
    /// refresh. It may be applied late, or never. Stamped when the plan
    /// completes, so `at_s` is not the decision time.
    Renew {
        /// The NIP-98 event id of the renew request.
        request: String,
        /// The main room.
        room: String,
        /// The renewing identity.
        identity: String,
        /// The caller's main seat and the side seats valid at decision time.
        seats: Vec<Renewed>,
    },
    /// An `UpdateParticipant` of a renewal, traced before it is sent.
    Update {
        /// The renewal it applies.
        request: String,
        /// The room.
        room: String,
        /// The participant's identity.
        identity: String,
        /// The `buzz.deadline` it sets.
        deadline_s: u64,
    },
    /// A verified LiveKit webhook arrived. An observation only: it may name a
    /// seat minted before this log, a foreign room, or no participant, and
    /// no other step may cite it.
    Webhook {
        /// The LiveKit event name, e.g. `participant_joined`.
        event: String,
        /// The participant's identity, if the event has one.
        identity: Option<String>,
        /// Its room, if the event has one, as LiveKit sent it.
        room: Option<String>,
    },
}

/// One step of the relay's trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HuddleStep {
    /// [`HUDDLE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Relay clock, Unix seconds.
    pub at_s: u64,
    /// The effect. Its scope is its room's name, never a separate field.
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

fn ours(prefix: &str, room: &str) -> bool {
    room.strip_prefix(prefix)
        .is_some_and(|r| r.starts_with(':'))
}

/// `TrackSource` values (livekit_models.proto): camera 1, microphone 2,
/// screen share 3.
fn sources(publish: Sources) -> &'static [i32] {
    match publish {
        Sources::None => &[],
        Sources::Mic => &[2],
        Sources::MicCameraScreen => &[1, 2, 3],
    }
}

/// The grant permits everything the seat's live permissions allow.
pub fn covers(grant: Grant, seat: &Wire) -> bool {
    let Wire {
        can_subscribe,
        can_publish,
        can_publish_data,
        can_publish_sources,
        hidden,
        recorder,
        can_update_metadata,
        agent,
        can_subscribe_metrics,
        can_manage_agent_session,
    } = seat;
    let allowed = sources(grant.publish);
    // Publishing with no source list is publishing anything.
    let publish = !can_publish
        || (!can_publish_sources.is_empty()
            && can_publish_sources.iter().all(|s| allowed.contains(s)));
    publish
        && (!can_subscribe || grant.subscribe)
        && ![
            can_publish_data,
            hidden,
            recorder,
            can_update_metadata,
            agent,
            can_subscribe_metrics,
            can_manage_agent_session,
        ]
        .into_iter()
        .any(|b| *b)
}

/// A seat: (room, identity).
type Seat = (String, String);

/// Replay the relay's whole trace. `prefix` is the relay's room prefix.
/// Strict: every obligation must be met by the end of the trace.
pub fn check_log(prefix: &str, trace: &[HuddleStep]) -> Result<(), HuddleError> {
    if trace.is_empty() {
        return Err(HuddleError {
            step: 0,
            detail: "empty trace".into(),
        });
    }
    let mut requests: HashSet<Seat> = HashSet::new();
    let mut passes: HashSet<String> = HashSet::new();
    let mut leaves: HashMap<String, String> = HashMap::new();
    // Per renew request, each seat it may still refresh once, and its deadline.
    let mut renewals: HashMap<String, HashMap<Seat, u64>> = HashMap::new();
    // Each room a pass or leave must list, and the step that owes it.
    let mut unlisted: HashMap<(Cause, String), usize> = HashMap::new();
    // Each identity a pass listed and must judge exactly once.
    let mut unjudged: HashMap<(String, Seat), usize> = HashMap::new();
    // Per seat: the causes that may still remove it (each at most once), and
    // the step since which it is owed a removal, if it is.
    let mut owed: HashMap<Seat, (HashSet<Cause>, Option<usize>)> = HashMap::new();

    for (i, s) in trace.iter().enumerate() {
        let fail = |detail: String| HuddleError { step: i, detail };
        if s.schema_version != HUDDLE_SCHEMA_VERSION {
            return Err(fail(format!("schema {}", s.schema_version)));
        }
        let canonical = |room: &str| {
            parse_room(prefix, room).ok_or_else(|| fail(format!("room {room:?} does not parse")))
        };
        let our = |room: &str| {
            ours(prefix, room)
                .then_some(())
                .ok_or_else(|| fail(format!("room {room:?} is not ours")))
        };
        let judge = |room: &str, d: &Decision| -> Result<Option<Grant>, HuddleError> {
            let (c, _, agent) = canonical(room)?;
            let named = d
                .agent
                .as_ref()
                .map(|a| (a.key.clone(), a.admission.clone()));
            if named != agent {
                return Err(fail(
                    "decision's agent is not the one the room names".into(),
                ));
            }
            Ok(table(d, c, agent.is_some()))
        };
        let mut owe = |room: &str, identity: &str, cause: Cause| {
            let (causes, since) = owed.entry((room.into(), identity.into())).or_default();
            causes.insert(cause);
            since.get_or_insert(i);
        };
        let mut verdict = |pass: &str, room: &str, identity: &str| {
            unjudged
                .remove(&(pass.into(), (room.into(), identity.into())))
                .map(|_| ())
                .ok_or_else(|| {
                    fail(format!(
                        "verdict on {identity} in {room}, which pass {pass:?} did not list or already judged"
                    ))
                })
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
                        "mint without a request, or a second mint of this room by request {request:?}"
                    )));
                }
                let table = judge(room, decision)?;
                if table != Some(*grant) {
                    return Err(fail(format!("minted {grant:?}, table says {table:?}")));
                }
            }
            HuddleAction::Refuse { room, decision } => {
                if let Some(g) = judge(room, decision)? {
                    return Err(fail(format!("refused a seat the table grants: {g:?}")));
                }
            }
            HuddleAction::Pass { pass, rooms } => {
                if pass.is_empty() || !passes.insert(pass.clone()) {
                    return Err(fail(format!("pass id {pass:?} is empty or reused")));
                }
                for room in rooms {
                    our(room)?;
                    unlisted.insert((Cause::Pass(pass.clone()), room.clone()), i);
                }
            }
            HuddleAction::Listing {
                scope,
                room,
                identities,
            } => {
                if unlisted.remove(&(scope.clone(), room.clone())).is_none() {
                    return Err(fail(format!(
                        "{scope:?} did not ask to list {room:?}, or already did"
                    )));
                }
                for identity in identities.iter().flatten() {
                    match scope {
                        Cause::Pass(pass) => {
                            unjudged.insert((pass.clone(), (room.clone(), identity.clone())), i);
                        }
                        // Every seat in a leaving agent's side room depends on it.
                        Cause::Leave(request) => {
                            if *identity != leaves[request] {
                                owe(room, identity, scope.clone());
                            }
                        }
                    }
                }
            }
            HuddleAction::Keep {
                pass,
                room,
                identity,
                decision,
                seat,
            } => {
                verdict(pass, room, identity)?;
                let p = &decision.party;
                if *identity != ident(&p.key, &p.admission) {
                    return Err(fail("kept a different identity than it judged".into()));
                }
                let grant = judge(room, decision)?;
                if !grant.is_some_and(|g| covers(g, seat)) {
                    return Err(fail(format!("kept {seat:?}, table allows {grant:?}")));
                }
            }
            HuddleAction::Deny {
                pass,
                room,
                identity,
            } => {
                verdict(pass, room, identity)?;
                owe(room, identity, Cause::Pass(pass.clone()));
            }
            HuddleAction::Unavailable {
                pass,
                room,
                identity,
            } => verdict(pass, room, identity)?,
            HuddleAction::Leave {
                request,
                room,
                identity,
                rooms,
            } => {
                let (c, h, agent) = canonical(room)?;
                if agent.is_some() || parse_ident(identity).is_none() {
                    return Err(fail("leave of a non-main room or a bad identity".into()));
                }
                if !hex(request, 64) {
                    return Err(fail(format!("leave without a request ({request:?})")));
                }
                leaves.insert(request.clone(), identity.clone());
                let cause = Cause::Leave(request.clone());
                owe(room, identity, cause.clone());
                for side in rooms.iter().flatten() {
                    let (sc, sh, agent) = canonical(side)?;
                    let Some(agent) = agent.filter(|_| (sc, sh) == (c, h)) else {
                        return Err(fail(format!("{side:?} is not a side room of {room:?}")));
                    };
                    owe(side, identity, cause.clone());
                    if ident(&agent.0, &agent.1) == *identity {
                        unlisted.insert((cause.clone(), side.clone()), i);
                    }
                }
            }
            HuddleAction::Remove {
                cause,
                room,
                identity,
                revoke_ts_s,
            } => {
                if revoke_ts_s.abs_diff(s.at_s) > REVOKE_SKEW_S {
                    return Err(fail(format!(
                        "revoke_ts_s {revoke_ts_s} is not seconds near {}",
                        s.at_s
                    )));
                }
                // Any owed cause satisfies the seat; the others stay valid, so
                // a concurrent deny and leave may each remove it once.
                let owing = owed.get_mut(&(room.clone(), identity.clone()));
                let Some((causes, since)) = owing.filter(|(c, _)| c.contains(cause)) else {
                    return Err(fail(format!(
                        "removed {identity} from {room}, which {cause:?} does not owe"
                    )));
                };
                causes.remove(cause);
                *since = None;
            }
            HuddleAction::Renew {
                request,
                room,
                identity,
                seats,
            } => {
                let (c, h, agent) = canonical(room)?;
                if agent.is_some() || parse_ident(identity).is_none() {
                    return Err(fail("renew of a non-main room or a bad identity".into()));
                }
                if !hex(request, 64) || renewals.contains_key(request) {
                    return Err(fail(format!(
                        "renew without a request, or reused ({request:?})"
                    )));
                }
                let mut decided = HashMap::new();
                for r in seats {
                    let (sc, sh, agent) = canonical(&r.room)?;
                    let caller = r.identity == *identity;
                    let mine = match &agent {
                        None => r.room == *room && caller,
                        Some(a) => (sc, sh) == (c, h) && (caller || ident(&a.0, &a.1) == *identity),
                    };
                    if !mine {
                        return Err(fail(format!(
                            "renewal of {} in {}, which is not the caller's to renew",
                            r.identity, r.room
                        )));
                    }
                    let p = &r.decision.party;
                    if r.identity != ident(&p.key, &p.admission) {
                        return Err(fail("renewed a different identity than it judged".into()));
                    }
                    let grant = judge(&r.room, &r.decision)?;
                    if !grant.is_some_and(|g| covers(g, &r.seat)) {
                        return Err(fail(format!(
                            "renewed {:?}, table allows {grant:?}",
                            r.seat
                        )));
                    }
                    decided.insert((r.room.clone(), r.identity.clone()), r.deadline_s);
                }
                // The caller's lease bounds every side seat, each
                // `min(holder, agent)` with the caller one of the two. No timing
                // check: the step is stamped when the plan completes.
                let Some(&lease) = decided.get(&(room.clone(), identity.clone())) else {
                    return Err(fail("renewal without the caller's main seat".into()));
                };
                if decided.values().any(|&d| d > lease) {
                    return Err(fail("renewed a side seat past the caller's lease".into()));
                }
                renewals.insert(request.clone(), decided);
            }
            HuddleAction::Update {
                request,
                room,
                identity,
                deadline_s,
            } => {
                let decided = renewals
                    .get_mut(request)
                    .and_then(|d| d.remove(&(room.clone(), identity.clone())));
                if decided != Some(*deadline_s) {
                    return Err(fail(format!(
                        "updated {identity} in {room} to {deadline_s}, which renewal {request:?} did not decide, or already applied"
                    )));
                }
            }
            HuddleAction::Webhook { .. } => {}
        }
    }
    let open = owed
        .values()
        .filter_map(|(_, since)| *since)
        .map(|i| (i, "a seat owed a removal was never removed"))
        .chain(
            unlisted
                .values()
                .map(|&i| (i, "a room owed a listing was never listed")),
        )
        .chain(
            unjudged
                .values()
                .map(|&i| (i, "a listed seat was never judged")),
        );
    match open.min() {
        Some((step, detail)) => Err(HuddleError {
            step,
            detail: detail.into(),
        }),
        None => Ok(()),
    }
}
