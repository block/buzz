//! Concrete cases from the contract's grant table and the model's seeded
//! faults, written without `table`, so a defect shared by `decide` and its
//! spec still fails here.
use super::*;

const C: u128 = 0xaaaa;
const D: u128 = 0xbbbb;
const H: u128 = 0x1111;
const OWNER: Key = Key(1, 0, 0, 1);
const OTHER: Key = Key(2, 0, 0, 2);
const AGENT: Key = Key(3, 0, 0, 3);

fn human(key: Key, admission: u128, community: u128) -> Party {
    Party {
        key,
        admission,
        community,
        owner: None,
        authorized: true,
    }
}
fn agent(admission: u128, community: u128) -> Party {
    Party {
        key: AGENT,
        admission,
        community,
        owner: Some(OWNER),
        authorized: true,
    }
}
fn main(community: u128) -> Room {
    Room::Main {
        community,
        huddle: H,
    }
}
fn side(a: Party) -> Room {
    Room::Side {
        community: a.community,
        huddle: H,
        agent: a,
    }
}
const HUMAN_MAIN: Grant = Grant {
    publish: Sources::MicCameraScreen,
    subscribe: true,
};
const AGENT_MAIN: Grant = Grant {
    publish: Sources::Mic,
    subscribe: false,
};
const AGENT_SIDE: Grant = Grant {
    publish: Sources::None,
    subscribe: true,
};
const OWNER_SIDE: Grant = Grant {
    publish: Sources::Mic,
    subscribe: false,
};

#[test]
fn grant_table() {
    let a = agent(9, C);
    assert_eq!(decide(&human(OWNER, 1, C), &main(C)), Some(HUMAN_MAIN));
    assert_eq!(decide(&a, &main(C)), Some(AGENT_MAIN));
    assert_eq!(decide(&a, &side(a)), Some(AGENT_SIDE));
    assert_eq!(decide(&human(OWNER, 1, C), &side(a)), Some(OWNER_SIDE));
}

#[test]
fn unauthorized_gets_nothing() {
    let a = agent(9, C);
    let lost = Party {
        authorized: false,
        ..human(OWNER, 1, C)
    };
    assert_eq!(decide(&lost, &main(C)), None);
    assert_eq!(decide(&lost, &side(a)), None);
    // The owner may not stay in the side room of an agent that lost authority.
    let gone = Party {
        authorized: false,
        ..a
    };
    assert_eq!(decide(&human(OWNER, 1, C), &side(gone)), None);
    assert_eq!(decide(&gone, &side(gone)), None);
}

// Faults `client-community`, `side-unscoped`.
#[test]
fn community_is_the_rooms() {
    let a = agent(9, C);
    assert_eq!(decide(&human(OWNER, 1, D), &main(C)), None);
    assert_eq!(decide(&human(OWNER, 1, D), &side(a)), None);
    // A side room named in D for an agent admitted in C.
    let crossed = Room::Side {
        community: D,
        huddle: H,
        agent: a,
    };
    assert_eq!(decide(&human(OWNER, 1, D), &crossed), None);
    assert_eq!(decide(&a, &crossed), None);
}

// Faults `side-any-member`, `agent-publishes-side`.
#[test]
fn only_the_owner_publishes_in_a_side_room() {
    let a = agent(9, C);
    assert_eq!(decide(&human(OTHER, 2, C), &side(a)), None);
    // Another admission of the agent's own key, or another agent of the owner.
    assert_eq!(decide(&agent(10, C), &side(a)), None);
    let sibling = Party {
        key: Key(4, 0, 0, 4),
        ..agent(11, C)
    };
    assert_eq!(decide(&sibling, &side(a)), None);
    // A human key that equals the agent's own: no publish without ownership.
    assert_eq!(decide(&human(AGENT, 12, C), &side(a)), None);
    assert_eq!(decide(&a, &side(a)).unwrap().publish, Sources::None);
}

// Fault `agent-hears-main`.
#[test]
fn agent_is_deaf_in_main() {
    assert!(!decide(&agent(9, C), &main(C)).unwrap().subscribe);
}

#[test]
fn a_side_room_needs_an_agent() {
    let h = human(OTHER, 2, C);
    assert_eq!(decide(&h, &side(h)), None);
    assert_eq!(decide(&human(OWNER, 1, C), &side(h)), None);
}

#[test]
fn names_round_trip() {
    let key = Key(0xdead, 1, u64::MAX, 0);
    let names = [
        Name::Main {
            community: C,
            huddle: H,
        },
        Name::Side {
            community: C,
            huddle: H,
            agent: key,
            admission: u128::MAX,
        },
    ];
    for n in names {
        let s = room_name("buzz", n);
        assert!(s.len() <= 256, "LiveKit's default max_room_name_length");
        assert_eq!(parse_room("buzz", &s), Some(n), "{s}");
        assert_eq!(parse_room("other", &s), None);
    }
    let id = identity(key, 7);
    assert_eq!(id.len(), 97);
    assert_eq!(parse_identity(&id), Some((key, 7)));
}

#[test]
fn names_are_canonical() {
    let main = room_name(
        "buzz",
        Name::Main {
            community: C,
            huddle: H,
        },
    );
    let side = room_name(
        "buzz",
        Name::Side {
            community: C,
            huddle: H,
            agent: OWNER,
            admission: 1,
        },
    );
    let bad = [
        String::new(),
        "buzz".into(),
        "buzz:".into(),
        main.to_uppercase(),
        format!("{main}:"),
        format!("{main}:agent"),
        format!("{main}:agent:"),
        format!("{main}:other:{}", identity(OWNER, 1)),
        format!("{side}:x"),
        side.replacen("buzz", "buzzx", 1),
        main.replacen('-', "", 1),
        format!("x{main}"),
    ];
    for s in &bad {
        assert_eq!(parse_room("buzz", s), None, "{s:?}");
    }
    assert_eq!(parse_room("", &main.replacen("buzz", "", 1)), None);
    let id = identity(Key(0xabcd, 0, 0, 0xef), 0xfa);
    assert_ne!(id.to_uppercase(), id);
    assert_ne!(main.to_uppercase(), main);
    for s in [
        id.to_uppercase(),
        format!("{id}0"),
        id[1..].to_string(),
        id.replacen(':', "", 1),
        format!("+{}", &id[1..]),
    ] {
        assert_eq!(parse_identity(&s), None, "{s:?}");
    }
}
