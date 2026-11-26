//! Huddle trace fixtures. `livekit_good.jsonl` is a huddle where an owner
//! seats an agent, a sweep judges every seat, and the agent leaves. Each `livekit_bad_*`
//! fixture is that trace with ONE edit, so each one fails only for the rule
//! it names, and the good trace passing shows the edit is what fails it.
//!
//! Like `replay_fixtures.rs`, the committed JSONL must equal the typed
//! builder byte for byte; `BUZZ_CONFORMANCE_UPDATE=1` rewrites it.
use std::path::PathBuf;

use buzz_conformance::livekit::*;
use uuid::Uuid;

const PREFIX: &str = "buzz";
const T: u64 = 1_795_640_000;
const C: Uuid = Uuid::from_u128(0xaaaa_0000_0000_0000_0000_0000_0000_0001);
const D: Uuid = Uuid::from_u128(0xbbbb_0000_0000_0000_0000_0000_0000_0002);
const H2: Uuid = Uuid::from_u128(0xcafe_0000_0000_0000_0000_0000_0000_0020);
const H: Uuid = Uuid::from_u128(0xcafe_0000_0000_0000_0000_0000_0000_0010);

fn key(b: char) -> String {
    b.to_string().repeat(64)
}
fn adm(b: char) -> String {
    b.to_string().repeat(32)
}
fn human(k: char, a: char) -> Party {
    Party {
        key: key(k),
        admission: adm(a),
        community: C,
        owner: None,
        authorized: true,
    }
}
fn agent() -> Party {
    Party {
        owner: Some(key('1')),
        ..human('3', 'c')
    }
}
fn owner() -> Party {
    human('1', 'a')
}
fn id(p: &Party) -> String {
    format!("{}:{}", p.key, p.admission)
}
fn main_room(c: Uuid) -> String {
    format!("{PREFIX}:{c}:{H}")
}
fn side_room() -> String {
    format!("{}:agent:{}", main_room(C), id(&agent()))
}
fn step(n: u64, action: HuddleAction) -> HuddleStep {
    HuddleStep {
        schema_version: HUDDLE_SCHEMA_VERSION,
        at_s: T + n,
        action,
    }
}
fn mint(
    n: u64,
    room: String,
    party: Party,
    agent: Option<Party>,
    publish: Sources,
    subscribe: bool,
) -> HuddleStep {
    let request = format!("{n:064x}");
    step(
        n,
        HuddleAction::Mint {
            request,
            room,
            grant: Grant { publish, subscribe },
            decision: Decision { party, agent },
        },
    )
}

fn wire(publish: &[i32], subscribe: bool) -> Wire {
    Wire {
        can_subscribe: subscribe,
        can_publish: !publish.is_empty(),
        can_publish_data: false,
        can_publish_sources: publish.to_vec(),
        hidden: false,
        recorder: false,
        can_update_metadata: false,
        agent: false,
        can_subscribe_metrics: false,
        can_manage_agent_session: false,
    }
}
const MIC: i32 = 2;
const CAMERA: i32 = 1;
fn pass() -> String {
    "pass-1".into()
}
fn leave() -> String {
    format!("{:064x}", 99)
}
fn other() -> Party {
    human('2', 'b')
}

/// An owner seats an agent. A sweep keeps the agent, cannot read the owner's
/// main authority, and denies the owner's side seat. Then the agent leaves.
fn good() -> Vec<HuddleStep> {
    vec![
        mint(
            1,
            main_room(C),
            owner(),
            None,
            Sources::MicCameraScreen,
            true,
        ),
        mint(2, main_room(C), agent(), None, Sources::Mic, false),
        mint(3, side_room(), agent(), Some(agent()), Sources::None, true),
        mint(4, side_room(), owner(), Some(agent()), Sources::Mic, false),
        step(
            5,
            HuddleAction::Webhook {
                event: "participant_joined".into(),
                identity: Some(id(&owner())),
                room: Some(side_room()),
            },
        ),
        step(
            6,
            HuddleAction::Refuse {
                room: side_room(),
                decision: Decision {
                    party: other(),
                    agent: Some(agent()),
                },
            },
        ),
        step(
            7,
            HuddleAction::Pass {
                pass: pass(),
                rooms: vec![main_room(C), side_room()],
            },
        ),
        step(
            8,
            HuddleAction::Listing {
                scope: Cause::Pass(pass()),
                room: main_room(C),
                identities: Some(vec![id(&owner()), id(&agent())]),
            },
        ),
        step(
            9,
            HuddleAction::Listing {
                scope: Cause::Pass(pass()),
                room: side_room(),
                identities: Some(vec![id(&agent()), id(&owner())]),
            },
        ),
        step(
            10,
            HuddleAction::Keep {
                pass: pass(),
                room: main_room(C),
                identity: id(&agent()),
                decision: Decision {
                    party: agent(),
                    agent: None,
                },
                seat: wire(&[MIC], false),
            },
        ),
        step(
            11,
            HuddleAction::Unavailable {
                pass: pass(),
                room: main_room(C),
                identity: id(&owner()),
            },
        ),
        step(
            12,
            HuddleAction::Keep {
                pass: pass(),
                room: side_room(),
                identity: id(&agent()),
                decision: Decision {
                    party: agent(),
                    agent: Some(agent()),
                },
                seat: wire(&[], true),
            },
        ),
        step(
            13,
            HuddleAction::Deny {
                pass: pass(),
                room: side_room(),
                identity: id(&owner()),
            },
        ),
        step(
            14,
            HuddleAction::Remove {
                cause: Cause::Pass(pass()),
                room: side_room(),
                identity: id(&owner()),
                revoke_ts_s: T + 44,
            },
        ),
        step(
            15,
            HuddleAction::Leave {
                request: leave(),
                room: main_room(C),
                identity: id(&agent()),
                rooms: Some(vec![side_room()]),
            },
        ),
        step(
            16,
            HuddleAction::Remove {
                cause: Cause::Leave(leave()),
                room: main_room(C),
                identity: id(&agent()),
                revoke_ts_s: T + 46,
            },
        ),
        step(
            17,
            HuddleAction::Listing {
                scope: Cause::Leave(leave()),
                room: side_room(),
                identities: Some(vec![id(&agent())]),
            },
        ),
        step(
            18,
            HuddleAction::Remove {
                cause: Cause::Leave(leave()),
                room: side_room(),
                identity: id(&agent()),
                revoke_ts_s: T + 48,
            },
        ),
        mint(19, side_room(), owner(), Some(agent()), Sources::Mic, false),
        step(20, renew()),
        update(21, main_room(C)),
        update(22, side_room()),
    ]
}

fn renew_request() -> String {
    format!("{:064x}", 98)
}
/// The owner renews its main seat and its seat in its agent's side room.
fn renew() -> HuddleAction {
    let seat = |room: String, agent: Option<Party>, wire: Wire| Renewed {
        room,
        identity: id(&owner()),
        decision: Decision {
            party: owner(),
            agent,
        },
        seat: wire,
        deadline_s: T + 140,
    };
    HuddleAction::Renew {
        request: renew_request(),
        room: main_room(C),
        identity: id(&owner()),
        seats: vec![
            seat(main_room(C), None, wire(&[CAMERA, MIC, 3], true)),
            seat(side_room(), Some(agent()), wire(&[MIC], false)),
        ],
    }
}
fn update(n: u64, room: String) -> HuddleStep {
    step(
        n,
        HuddleAction::Update {
            request: renew_request(),
            room,
            identity: id(&owner()),
            deadline_s: T + 140,
        },
    )
}
fn renewed(t: &mut [HuddleStep]) -> &mut Vec<Renewed> {
    match action(t, 19) {
        HuddleAction::Renew { seats, .. } => seats,
        _ => unreachable!(),
    }
}

fn edit(f: impl FnOnce(&mut Vec<HuddleStep>)) -> Vec<HuddleStep> {
    let mut t = good();
    f(&mut t);
    t
}
fn action(t: &mut [HuddleStep], i: usize) -> &mut HuddleAction {
    &mut t[i].action
}

/// (fixture, trace, step the checker must name, or None for the good trace)
///
/// Good steps: 0-3 mints, 4 webhook, 5 refuse, 6 pass, 7-8 listings,
/// 9 keep agent main, 10 unavailable owner main, 11 keep agent side,
/// 12 deny owner side, 13 remove it, 14 agent leaves, 15 remove its main,
/// 16 the leave lists its side room, 17 remove its side seat,
/// 18 the owner rejoins the side room, 19 the owner's renewal is decided,
/// 20-21 it is applied to the main and side seat.
///
/// A bare keep without `decide` inputs is not representable: `Keep` requires
/// them, and there is no keep outcome on `Deny`/`Unavailable`.
fn cases() -> Vec<(&'static str, Vec<HuddleStep>, Option<usize>)> {
    vec![
        ("livekit_good", good(), None),
        // Fault `empty-room`.
        (
            "livekit_bad_empty_room",
            edit(|t| {
                if let HuddleAction::Mint { room, .. } = action(t, 0) {
                    room.clear()
                }
            }),
            Some(0),
        ),
        // Fault `client-community`: the room names another community.
        (
            "livekit_bad_foreign_room",
            edit(|t| {
                if let HuddleAction::Mint { room, .. } = action(t, 0) {
                    *room = main_room(D)
                }
            }),
            Some(0),
        ),
        // A removal aimed at the same huddle in another community: the seat
        // in this community is left in place.
        (
            "livekit_bad_remove_foreign_room",
            edit(|t| {
                if let HuddleAction::Remove { room, .. } = action(t, 13) {
                    *room = main_room(D)
                }
            }),
            Some(13),
        ),
        // Fault `side-unscoped`: the agent admission is from D.
        (
            "livekit_bad_side_agent_foreign",
            edit(|t| {
                if let HuddleAction::Mint { decision, .. } = action(t, 3) {
                    decision.agent.as_mut().unwrap().community = D
                }
            }),
            Some(3),
        ),
        // Fault `side-unscoped`: an admission from D seated in C's side room.
        (
            "livekit_bad_cross_community",
            edit(|t| {
                if let HuddleAction::Mint { decision, .. } = action(t, 3) {
                    decision.party.community = D
                }
            }),
            Some(3),
        ),
        // Fault `agent-hears-main`.
        (
            "livekit_bad_agent_hears_main",
            edit(|t| {
                if let HuddleAction::Mint { grant, .. } = action(t, 1) {
                    grant.subscribe = true
                }
            }),
            Some(1),
        ),
        // Fault `agent-publishes-side`.
        (
            "livekit_bad_agent_publishes_side",
            edit(|t| {
                if let HuddleAction::Mint { grant, .. } = action(t, 2) {
                    grant.publish = Sources::Mic
                }
            }),
            Some(2),
        ),
        // Fault `side-any-member`: a non-owner gets the owner's side seat.
        (
            "livekit_bad_side_non_owner",
            edit(|t| {
                if let HuddleAction::Mint { decision, .. } = action(t, 3) {
                    decision.party = other()
                }
            }),
            Some(3),
        ),
        // A valid side token for another agent's room.
        (
            "livekit_bad_wrong_agent",
            edit(|t| {
                if let HuddleAction::Mint { decision, .. } = action(t, 3) {
                    decision.agent = Some(Party {
                        admission: adm('d'),
                        ..agent()
                    })
                }
            }),
            Some(3),
        ),
        // One request mints the same room twice: the owner's side mint reuses
        // the agent's request for that room.
        (
            "livekit_bad_request_reused",
            edit(|t| {
                if let HuddleAction::Mint { request, .. } = action(t, 3) {
                    *request = format!("{:064x}", 3)
                }
            }),
            Some(3),
        ),
        (
            "livekit_bad_refused_owner",
            edit(|t| {
                if let HuddleAction::Refuse { decision, .. } = action(t, 5) {
                    decision.party = owner()
                }
            }),
            Some(5),
        ),
        // A pass omits a room it read: its seats would go unjudged.
        (
            "livekit_bad_pass_room_dropped",
            edit(|t| {
                if let HuddleAction::Pass { rooms, .. } = action(t, 6) {
                    rooms.pop();
                }
            }),
            Some(8),
        ),
        // A pass names a room it never lists.
        (
            "livekit_bad_room_unlisted",
            edit(|t| {
                if let HuddleAction::Pass { rooms, .. } = action(t, 6) {
                    rooms.push(format!("{}:agent:{}", main_room(C), id(&other())));
                }
            }),
            Some(6),
        ),
        // A listing omits a participant; judging it is not covered.
        (
            "livekit_bad_listing_dropped",
            edit(|t| {
                if let HuddleAction::Listing { identities, .. } = action(t, 7) {
                    identities.as_mut().unwrap().pop();
                }
            }),
            Some(9),
        ),
        // A listed participant is never judged (the sweep went silent on it).
        (
            "livekit_bad_unjudged",
            edit(|t| {
                t.remove(10);
            }),
            Some(7),
        ),
        // One participant judged twice in a pass.
        (
            "livekit_bad_judged_twice",
            edit(|t| {
                if let HuddleAction::Unavailable { identity, .. } = action(t, 10) {
                    *identity = id(&agent())
                }
            }),
            Some(10),
        ),
        // A keep whose inputs are someone else's.
        (
            "livekit_bad_keep_identity",
            edit(|t| {
                if let HuddleAction::Keep { decision, .. } = action(t, 9) {
                    decision.party = owner()
                }
            }),
            Some(9),
        ),
        // Kept a seat the table does not authorize.
        (
            "livekit_bad_kept_unauthorized",
            edit(|t| {
                if let HuddleAction::Keep { decision, .. } = action(t, 9) {
                    decision.party.authorized = false
                }
            }),
            Some(9),
        ),
        // Kept a seat whose live permissions exceed the grant: a camera.
        (
            "livekit_bad_kept_wide",
            edit(|t| {
                if let HuddleAction::Keep { seat, .. } = action(t, 9) {
                    seat.can_publish_sources.push(CAMERA)
                }
            }),
            Some(9),
        ),
        // Publishing with an empty source list is publishing anything.
        (
            "livekit_bad_kept_unrestricted",
            edit(|t| {
                if let HuddleAction::Keep { seat, .. } = action(t, 9) {
                    seat.can_publish_sources.clear()
                }
            }),
            Some(9),
        ),
        // A privilege outside the grant table: data packets.
        (
            "livekit_bad_kept_data",
            edit(|t| {
                if let HuddleAction::Keep { seat, .. } = action(t, 9) {
                    seat.can_publish_data = true
                }
            }),
            Some(9),
        ),
        // The agent hears the main room after all.
        (
            "livekit_bad_kept_hearing",
            edit(|t| {
                if let HuddleAction::Keep { seat, .. } = action(t, 9) {
                    seat.can_subscribe = true
                }
            }),
            Some(9),
        ),
        // Fault `sweep-main-only`: the side seat is denied, never removed.
        (
            "livekit_bad_unremoved",
            edit(|t| {
                t.remove(13);
            }),
            Some(12),
        ),
        // Unreadable authority is not a denial: no removal this pass.
        (
            "livekit_bad_removed_unavailable",
            edit(|t| {
                if let HuddleAction::Deny {
                    pass,
                    room,
                    identity,
                } = action(t, 12).clone()
                {
                    t[12].action = HuddleAction::Unavailable {
                        pass,
                        room,
                        identity,
                    }
                }
            }),
            Some(13),
        ),
        // A removal claims a cause that owes nothing yet.
        (
            "livekit_bad_remove_wrong_cause",
            edit(|t| {
                if let HuddleAction::Remove { cause, .. } = action(t, 13) {
                    *cause = Cause::Leave(leave())
                }
            }),
            Some(13),
        ),
        // revoke_token_ts in milliseconds (livekit-api's doc comment).
        (
            "livekit_bad_revoke_ms",
            edit(|t| {
                if let HuddleAction::Remove { revoke_ts_s, .. } = action(t, 13) {
                    *revoke_ts_s = (T + 44) * 1000
                }
            }),
            Some(13),
        ),
        // A dependent of the leaving agent stays in its side room.
        (
            "livekit_bad_leave_dependent_kept",
            edit(|t| {
                if let HuddleAction::Listing { identities, .. } = action(t, 16) {
                    identities.as_mut().unwrap().push(id(&owner()))
                }
            }),
            Some(16),
        ),
        // The leave never lists its own side room.
        (
            "livekit_bad_leave_unlisted",
            edit(|t| {
                t.remove(16);
            }),
            Some(14),
        ),
        // The leave never tombstones its own main seat.
        (
            "livekit_bad_leave_main_kept",
            edit(|t| {
                t.remove(15);
            }),
            Some(14),
        ),
        (
            "livekit_bad_schema",
            edit(|t| t[0].schema_version = 1),
            Some(0),
        ),
        // The sweep judges a room outside its prefix.
        (
            "livekit_bad_pass_foreign",
            edit(|t| {
                if let HuddleAction::Pass { rooms, .. } = action(t, 6) {
                    rooms.push(format!("other:{C}:{H}"));
                }
                t.insert(
                    9,
                    step(
                        9,
                        HuddleAction::Listing {
                            scope: Cause::Pass(pass()),
                            room: format!("other:{C}:{H}"),
                            identities: Some(vec![]),
                        },
                    ),
                );
            }),
            Some(6),
        ),
        // A leave aimed at a side room rather than a main admission.
        (
            "livekit_bad_leave_side",
            edit(|t| {
                if let HuddleAction::Leave { room, .. } = action(t, 14) {
                    *room = side_room()
                }
            }),
            Some(14),
        ),
        // A leave that claims, and removes from, a side room of another
        // community.
        (
            "livekit_bad_leave_foreign_side",
            edit(|t| {
                let foreign_side = format!("{PREFIX}:{D}:{H}:agent:{}", id(&other()));
                if let HuddleAction::Leave { rooms, .. } = action(t, 14) {
                    rooms.as_mut().unwrap().push(foreign_side.clone());
                }
                t.push(step(
                    19,
                    HuddleAction::Remove {
                        cause: Cause::Leave(leave()),
                        room: foreign_side,
                        identity: id(&agent()),
                        revoke_ts_s: T + 49,
                    },
                ));
            }),
            Some(14),
        ),
        // The invariant: a seat the decision did not record is never updated.
        (
            "livekit_bad_renew_unrecorded",
            edit(|t| {
                renewed(t).pop();
            }),
            Some(21),
        ),
        // One decision refreshes a seat at most once.
        (
            "livekit_bad_renew_applied_twice",
            edit(|t| t.push(update(23, side_room()))),
            Some(22),
        ),
        // A dependent whose live permissions exceed the table cannot be recorded.
        (
            "livekit_bad_renew_invalid_side",
            edit(|t| renewed(t)[1].seat.can_publish_data = true),
            Some(19),
        ),
        // A dependent the table refuses on its inputs cannot be recorded.
        (
            "livekit_bad_renew_unauthorized",
            edit(|t| renewed(t)[1].decision.party.authorized = false),
            Some(19),
        ),
        (
            "livekit_bad_renew_identity",
            edit(|t| renewed(t)[0].decision.party = other()),
            Some(19),
        ),
        // A renewal reaches only the caller's own seats in its own huddle.
        (
            "livekit_bad_renew_foreign_side",
            edit(|t| renewed(t)[1].room = format!("{PREFIX}:{C}:{H2}:agent:{}", id(&agent()))),
            Some(19),
        ),
        (
            "livekit_bad_renew_not_callers",
            edit(|t| {
                renewed(t)[1] = Renewed {
                    room: side_room(),
                    identity: id(&agent()),
                    decision: Decision {
                        party: agent(),
                        agent: Some(agent()),
                    },
                    seat: wire(&[], true),
                    deadline_s: T + 140,
                }
            }),
            Some(19),
        ),
        (
            "livekit_bad_renew_other_huddle",
            edit(|t| {
                let mut s = renewed(t)[0].clone();
                s.room = format!("{PREFIX}:{C}:{H2}");
                renewed(t).push(s)
            }),
            Some(19),
        ),
        (
            "livekit_bad_renew_other_main",
            edit(|t| {
                let mut s = renewed(t)[0].clone();
                s.identity = id(&other());
                s.decision.party = other();
                renewed(t).push(s)
            }),
            Some(19),
        ),
        (
            "livekit_bad_renew_without_main",
            edit(|t| {
                renewed(t).remove(0);
            }),
            Some(19),
        ),
        (
            "livekit_bad_renew_side_room",
            edit(|t| {
                if let HuddleAction::Renew { room, .. } = action(t, 19) {
                    *room = side_room()
                }
            }),
            Some(19),
        ),
        (
            "livekit_bad_renew_side_past_lease",
            edit(|t| renewed(t)[1].deadline_s = T + 141),
            Some(19),
        ),
        (
            "livekit_bad_renew_unrequested",
            edit(|t| {
                if let HuddleAction::Renew { request, .. } = action(t, 19) {
                    request.clear()
                }
            }),
            Some(19),
        ),
        // Sending never extends a lease beyond what was decided.
        (
            "livekit_bad_renew_deadline",
            edit(|t| {
                if let HuddleAction::Update { deadline_s, .. } = action(t, 20) {
                    *deadline_s += 1
                }
            }),
            Some(20),
        ),
        (
            "livekit_bad_leave_unrequested",
            edit(|t| {
                if let HuddleAction::Leave { request, .. } = action(t, 14) {
                    request.clear()
                }
            }),
            Some(14),
        ),
    ]
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.jsonl"))
}

#[test]
fn fixtures_replay_with_their_verdicts() {
    let update = std::env::var("BUZZ_CONFORMANCE_UPDATE").is_ok();
    for (name, trace, want) in cases() {
        let jsonl: String = trace
            .iter()
            .map(|s| serde_json::to_string(s).unwrap() + "\n")
            .collect();
        let path = fixture(name);
        if update {
            std::fs::write(&path, &jsonl).unwrap();
        }
        let committed =
            std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("{name}: missing fixture"));
        assert_eq!(
            committed, jsonl,
            "{name}: committed fixture drifted from the builder"
        );
        let parsed: Vec<HuddleStep> = committed
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let got = check_log(PREFIX, &parsed);
        assert_eq!(got.as_ref().err().map(|e| e.step), want, "{name}: {got:?}");
    }
}

#[test]
fn every_bad_fixture_differs_from_good_in_one_step() {
    let g = good();
    for (name, trace, want) in cases().into_iter().skip(1) {
        let diff = (0..g.len().max(trace.len()))
            .filter(|&i| g.get(i) != trace.get(i))
            .count();
        // Deleting a step shifts the rest, so only edits are counted here.
        if trace.len() == g.len() {
            assert_eq!(diff, 1, "{name}");
        }
        assert!(want.is_some(), "{name}");
    }
}

#[test]
fn one_request_may_mint_several_rooms() {
    // `side_rooms` answers one request with a grant per agent: the owner's
    // seats in two agents' side rooms under step 3's request.
    let mut t = good();
    let other = Party {
        admission: adm('e'),
        ..agent()
    };
    let room = format!("{}:agent:{}", main_room(C), id(&other));
    t.insert(
        4,
        mint(
            3,
            room.clone(),
            other.clone(),
            Some(other.clone()),
            Sources::None,
            true,
        ),
    );
    t.insert(5, mint(4, room, owner(), Some(other), Sources::Mic, false));
    assert_eq!(check_log(PREFIX, &t), Ok(()));
    // The request id must still be a NIP-98 event id.
    let mut t = good();
    if let HuddleAction::Mint { request, .. } = &mut t[0].action {
        request.clear();
    }
    assert_eq!(check_log(PREFIX, &t).unwrap_err().step, 0);
}

#[test]
fn rooms_and_traces_outside_the_huddle_are_refused() {
    assert_eq!(check_log("other", &good()).unwrap_err().step, 0);
    assert!(check_log(PREFIX, &[]).is_err());
    for room in [
        main_room(C).to_uppercase(),
        format!("{}:", main_room(C)),
        format!("{}:agent", main_room(C)),
        format!("{}:x", side_room()),
        side_room().replacen(":agent:", ":other:", 1),
        main_room(C).replacen('-', "", 1),
    ] {
        let mut t = good();
        if let HuddleAction::Mint { room: r, .. } = &mut t[0].action {
            *r = room.clone();
        }
        assert_eq!(check_log(PREFIX, &t).unwrap_err().step, 0, "{room}");
    }
}

#[test]
fn a_failed_removal_is_owed_again_by_the_next_pass() {
    // Pass 1 denies a malformed participant and its removal fails (no step);
    // pass 2 denies it again and removes it under its own cause.
    let junk = "not-an-identity".to_string();
    let p = |n: u64, pass: &str| {
        vec![
            step(
                n,
                HuddleAction::Pass {
                    pass: pass.into(),
                    rooms: vec![main_room(C)],
                },
            ),
            step(
                n,
                HuddleAction::Listing {
                    scope: Cause::Pass(pass.into()),
                    room: main_room(C),
                    identities: Some(vec![junk.clone()]),
                },
            ),
            step(
                n,
                HuddleAction::Deny {
                    pass: pass.into(),
                    room: main_room(C),
                    identity: junk.clone(),
                },
            ),
        ]
    };
    let remove = step(
        40,
        HuddleAction::Remove {
            cause: Cause::Pass("p2".into()),
            room: main_room(C),
            identity: junk.clone(),
            revoke_ts_s: T + 70,
        },
    );
    let mut t = [p(1, "p1"), p(30, "p2")].concat();
    assert_eq!(check_log(PREFIX, &t).unwrap_err().step, 2);
    t.push(remove);
    assert_eq!(check_log(PREFIX, &t), Ok(()));
    // A reused pass id would let one listing stand for two passes.
    let mut reused = t.clone();
    if let HuddleAction::Pass { pass, .. } = &mut reused[3].action {
        *pass = "p1".into();
    }
    assert_eq!(check_log(PREFIX, &reused).unwrap_err().step, 3);
}

#[test]
fn every_privilege_outside_the_table_is_uncovered() {
    let grant = Grant {
        publish: Sources::MicCameraScreen,
        subscribe: true,
    };
    let base = wire(&[MIC, CAMERA, 3], true);
    assert!(covers(grant, &base));
    let flags: [fn(&mut Wire); 7] = [
        |w| w.can_publish_data = true,
        |w| w.hidden = true,
        |w| w.recorder = true,
        |w| w.can_update_metadata = true,
        |w| w.agent = true,
        |w| w.can_subscribe_metrics = true,
        |w| w.can_manage_agent_session = true,
    ];
    for (i, set) in flags.into_iter().enumerate() {
        let mut w = base.clone();
        set(&mut w);
        assert!(!covers(grant, &w), "flag {i}");
    }
    // Unknown and screen-share-audio sources are never in the table.
    for source in [0, 4, 99] {
        let mut w = base.clone();
        w.can_publish_sources.push(source);
        assert!(!covers(grant, &w), "source {source}");
    }
}

#[test]
fn a_concurrent_deny_and_leave_may_each_remove_once() {
    // The sweep denies the agent's main seat while the agent leaves; both
    // tombstones succeed: Deny(P), Leave(R), Remove(P), Remove(R).
    let mut t: Vec<HuddleStep> = good()[..14].to_vec();
    let main = main_room(C);
    let agent_id = id(&agent());
    if let HuddleAction::Keep { .. } = &t[9].action {
        t[9].action = HuddleAction::Deny {
            pass: pass(),
            room: main.clone(),
            identity: agent_id.clone(),
        };
    }
    let remove = |n: u64, cause: Cause| {
        step(
            n,
            HuddleAction::Remove {
                cause,
                room: main.clone(),
                identity: agent_id.clone(),
                revoke_ts_s: T + n + 30,
            },
        )
    };
    let leave_step = step(
        15,
        HuddleAction::Leave {
            request: leave(),
            room: main.clone(),
            identity: agent_id.clone(),
            rooms: Some(vec![]),
        },
    );
    t.push(leave_step);
    t.push(remove(16, Cause::Pass(pass())));
    t.push(remove(17, Cause::Leave(leave())));
    assert_eq!(check_log(PREFIX, &t), Ok(()));
    // Each cause removes once: a third removal by either fails.
    for cause in [Cause::Pass(pass()), Cause::Leave(leave())] {
        let mut extra = t.clone();
        extra.push(remove(18, cause));
        assert_eq!(check_log(PREFIX, &extra).unwrap_err().step, t.len());
    }
    // An unavailable verdict in a later pass adds no cause.
    let mut later = t.clone();
    later.extend([
        step(
            20,
            HuddleAction::Pass {
                pass: "pass-2".into(),
                rooms: vec![main.clone()],
            },
        ),
        step(
            20,
            HuddleAction::Listing {
                scope: Cause::Pass("pass-2".into()),
                room: main.clone(),
                identities: Some(vec![agent_id.clone(), id(&owner())]),
            },
        ),
        step(
            20,
            HuddleAction::Unavailable {
                pass: "pass-2".into(),
                room: main.clone(),
                identity: agent_id.clone(),
            },
        ),
        step(
            20,
            HuddleAction::Unavailable {
                pass: "pass-2".into(),
                room: main.clone(),
                identity: id(&owner()),
            },
        ),
    ]);
    assert_eq!(check_log(PREFIX, &later), Ok(()));
    later.push(remove(21, Cause::Pass("pass-2".into())));
    assert_eq!(check_log(PREFIX, &later).unwrap_err().step, later.len() - 1);
}

#[test]
fn a_decided_renewal_may_land_after_its_seat_is_denied() {
    // The model's late ApplyRenew: the decision recorded a valid side seat,
    // a pass denies it, and the update still lands once; the removal stays owed.
    let mut t = good();
    let applied = t.pop().unwrap();
    let side = side_room();
    let owner_id = id(&owner());
    t.extend([
        step(
            22,
            HuddleAction::Pass {
                pass: "pass-2".into(),
                rooms: vec![side.clone()],
            },
        ),
        step(
            22,
            HuddleAction::Listing {
                scope: Cause::Pass("pass-2".into()),
                room: side.clone(),
                identities: Some(vec![owner_id.clone()]),
            },
        ),
        step(
            22,
            HuddleAction::Deny {
                pass: "pass-2".into(),
                room: side.clone(),
                identity: owner_id.clone(),
            },
        ),
        applied,
    ]);
    assert_eq!(check_log(PREFIX, &t).unwrap_err().step, t.len() - 2);
    t.push(step(
        23,
        HuddleAction::Remove {
            cause: Cause::Pass("pass-2".into()),
            room: side,
            identity: owner_id,
            revoke_ts_s: T + 53,
        },
    ));
    assert_eq!(check_log(PREFIX, &t), Ok(()));
    // A side seat bounded by a dependency that has already lapsed is still
    // recordable: its deadline is decided, and the sweep tombstones it.
    let mut lapsed_side = good();
    renewed(&mut lapsed_side)[1].deadline_s = T + 10;
    if let HuddleAction::Update { deadline_s, .. } = &mut lapsed_side[21].action {
        *deadline_s = T + 10;
    }
    assert_eq!(check_log(PREFIX, &lapsed_side), Ok(()));
    // A decided renewal need never be applied: the lease just lapses.
    let mut unapplied = good();
    unapplied.truncate(20);
    assert_eq!(check_log(PREFIX, &unapplied), Ok(()));
    // A renewal is of a main seat, never of a side seat alone.
    let mut side_only = good();
    if let HuddleAction::Renew { room, seats, .. } = &mut side_only[19].action {
        *room = side_room();
        seats.remove(0);
    }
    side_only.truncate(20);
    assert_eq!(check_log(PREFIX, &side_only).unwrap_err().step, 19);
    // A renew request decides once.
    let mut reused = good();
    reused.insert(20, step(20, renew()));
    assert_eq!(check_log(PREFIX, &reused).unwrap_err().step, 20);
}

#[test]
fn a_leave_may_remove_a_seat_a_concurrent_pass_kept() {
    // Leaving does not revoke authority, so a pass racing the leave keeps the
    // seat; the leave's removal is still owed and legal after that keep.
    let mut t: Vec<HuddleStep> = good()[..15].to_vec();
    let main = main_room(C);
    t.extend([
        step(
            15,
            HuddleAction::Pass {
                pass: "pass-2".into(),
                rooms: vec![main.clone()],
            },
        ),
        step(
            15,
            HuddleAction::Listing {
                scope: Cause::Pass("pass-2".into()),
                room: main.clone(),
                identities: Some(vec![id(&agent())]),
            },
        ),
        step(
            15,
            HuddleAction::Keep {
                pass: "pass-2".into(),
                room: main.clone(),
                identity: id(&agent()),
                decision: Decision {
                    party: agent(),
                    agent: None,
                },
                seat: wire(&[MIC], false),
            },
        ),
    ]);
    t.extend(good()[15..].iter().cloned());
    assert_eq!(check_log(PREFIX, &t), Ok(()));
}

#[test]
fn a_webhook_is_an_observation_only() {
    // Verified notifications may name a seat minted before this log, a
    // foreign or malformed room, or no participant at all.
    let notes = [
        (Some(id(&other())), Some(main_room(C))),
        (Some("junk".into()), Some("other:x".into())),
        (None, Some(main_room(C))),
        (None, None),
    ];
    for (identity, room) in notes {
        let mut t = good();
        t[4].action = HuddleAction::Webhook {
            event: "room_finished".into(),
            identity,
            room,
        };
        assert_eq!(check_log(PREFIX, &t), Ok(()));
    }
}
