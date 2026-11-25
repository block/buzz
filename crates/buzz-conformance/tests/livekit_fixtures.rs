//! Huddle trace fixtures. `livekit_good.jsonl` is a huddle where an owner
//! seats an agent, loses authority and is swept out. Each `livekit_bad_*`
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
        community: C,
        huddle: H,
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

fn good() -> Vec<HuddleStep> {
    let lost = Party {
        authorized: false,
        ..owner()
    };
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
                identity: id(&owner()),
                room: side_room(),
            },
        ),
        step(
            6,
            HuddleAction::Refuse {
                room: side_room(),
                decision: Decision {
                    party: human('2', 'b'),
                    agent: Some(agent()),
                },
            },
        ),
        step(
            7,
            HuddleAction::Sweep {
                identity: id(&owner()),
                room: side_room(),
                valid: false,
                decision: Decision {
                    party: lost.clone(),
                    agent: Some(agent()),
                },
            },
        ),
        step(
            8,
            HuddleAction::Remove {
                identity: id(&owner()),
                room: side_room(),
                revoke_ts_s: T + 38,
            },
        ),
        step(
            9,
            HuddleAction::Sweep {
                identity: id(&owner()),
                room: main_room(C),
                valid: false,
                decision: Decision {
                    party: lost,
                    agent: None,
                },
            },
        ),
        step(
            10,
            HuddleAction::Remove {
                identity: id(&owner()),
                room: main_room(C),
                revoke_ts_s: T + 40,
            },
        ),
    ]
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
                if let HuddleAction::Remove { room, .. } = action(t, 9) {
                    *room = main_room(D)
                }
            }),
            Some(9),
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
                    decision.party = human('2', 'b')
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
            "livekit_bad_webhook_unminted",
            edit(|t| {
                if let HuddleAction::Webhook { identity, .. } = action(t, 4) {
                    *identity = id(&human('2', 'b'))
                }
            }),
            Some(4),
        ),
        // Fault `sweep-main-only`: the side room is judged invalid, never removed.
        (
            "livekit_bad_unremoved",
            edit(|t| {
                t.remove(7);
            }),
            Some(6),
        ),
        (
            "livekit_bad_sweep_kept",
            edit(|t| {
                if let HuddleAction::Sweep { valid, .. } = action(t, 6) {
                    *valid = true
                }
            }),
            Some(6),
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
        // revoke_token_ts in milliseconds (livekit-api's doc comment).
        (
            "livekit_bad_revoke_ms",
            edit(|t| {
                if let HuddleAction::Remove { revoke_ts_s, .. } = action(t, 7) {
                    *revoke_ts_s = (T + 38) * 1000
                }
            }),
            Some(7),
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
        let got = check_huddle(PREFIX, &parsed);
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
    assert_eq!(check_huddle(PREFIX, &t), Ok(()));
    // The request id must still be a NIP-98 event id.
    let mut t = good();
    if let HuddleAction::Mint { request, .. } = &mut t[0].action {
        request.clear();
    }
    assert_eq!(check_huddle(PREFIX, &t).unwrap_err().step, 0);
}

#[test]
fn rooms_and_traces_outside_the_huddle_are_refused() {
    let mut t = good();
    t[9].community = D;
    assert_eq!(check_huddle(PREFIX, &t).unwrap_err().step, 9);
    assert_eq!(check_huddle("other", &good()).unwrap_err().step, 0);
    assert!(check_huddle(PREFIX, &[]).is_err());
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
        assert_eq!(check_huddle(PREFIX, &t).unwrap_err().step, 0, "{room}");
    }
}
