use super::*;
use nostr::{Keys, Timestamp};

const FLOOR: &str =
    r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{},"max_grant_seconds":3600}}"#;

fn signed(tags: Vec<Tag>, content: &str) -> Event {
    EventBuilder::new(Kind::Custom(KIND_GOVERNANCE_COMMAND as u16), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(100))
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

fn tags() -> Vec<Tag> {
    [
        ("community", "00000000-0000-0000-0000-000000000001"),
        ("d", "floor"),
        ("prev", "absent"),
    ]
    .into_iter()
    .map(|(k, v)| Tag::parse([k, v]).unwrap())
    .collect()
}

#[test]
fn command_unbound() {
    assert!(Command::parse(&signed(tags(), FLOOR)).is_ok());
    for name in ["community", "d", "prev"] {
        let original = tags();
        let missing = original
            .iter()
            .filter(|t| t.as_slice()[0] != name)
            .cloned()
            .collect();
        assert!(
            Command::parse(&signed(missing, FLOOR)).is_err(),
            "missing {name}"
        );
        let mut duplicate = original.clone();
        duplicate.push(
            original
                .iter()
                .find(|t| t.as_slice()[0] == name)
                .unwrap()
                .clone(),
        );
        assert!(
            Command::parse(&signed(duplicate, FLOOR)).is_err(),
            "duplicate {name}"
        );
        let mut malformed = original;
        malformed.retain(|t| t.as_slice()[0] != name);
        malformed.push(Tag::parse([name, "floor", "extra"]).unwrap());
        assert!(
            Command::parse(&signed(malformed, FLOOR)).is_err(),
            "malformed {name}"
        );
    }
}

#[test]
fn command_signature_covers_body_and_address() {
    let mut event = signed(tags(), FLOOR);
    event.content = FLOOR.replace("3600", "3601");
    assert!(Command::parse(&event).is_err());
    let mut wrong = tags();
    wrong.retain(|t| t.as_slice()[0] != "d");
    wrong.push(Tag::parse(["d", "trusted"]).unwrap());
    assert!(Command::parse(&signed(wrong, FLOOR)).is_err());
}

#[test]
fn unknown_and_ambiguous_document_semantics_are_rejected() {
    for content in [
        FLOOR.replace("\"version\":1", "\"version\":2"),
        FLOOR.replace("\"version\":1", "\"version\":1,\"version\":1"),
        FLOOR.replace("\"labels\":{}", "\"labels\":{},\"labels\":{}"),
        FLOOR.replace("\"rules\":[]", "\"rules\":[],\"bypass\":true"),
        FLOOR.replace("\"floor\"", "\"future_floor\""),
        format!("{FLOOR} {FLOOR}"),
    ] {
        assert!(
            Document::parse(&content, &DocumentId::Floor).is_err(),
            "{content}"
        );
    }
}

#[test]
fn rules_keep_freshness_explicit_and_reject_unknown_requirements() {
    let id: DocumentId = format!("rules:30617:{}:repo", "a".repeat(64))
        .parse()
        .unwrap();
    for fresh in [true, false] {
        let value = serde_json::json!({"version":1,"body":{"type":"rules","rules":[{"id":"review","refs":["refs/heads/**"],"labels":{},"require":[{"type":"review","count":2,"group":null},{"type":"fresh_target","required":fresh}]}]}});
        assert!(Document::parse(&value.to_string(), &id).is_ok());
        // Change the typed discriminator independently of JSON field ordering.
        let mut bad_value = value;
        bad_value["body"]["rules"][0]["require"][0]["type"] = "future_review".into();
        assert!(Document::parse(&bad_value.to_string(), &id).is_err());
    }
}

#[test]
fn check_requirements_keep_version_1_rules_and_validate_new_fields() {
    let id: DocumentId = format!("rules:30617:{}:repo", "a".repeat(64))
        .parse()
        .unwrap();
    let rules = |req: serde_json::Value| {
        serde_json::json!({"version":1,"body":{"type":"rules","rules":[{"id":"r","refs":["refs/heads/main"],"labels":{},"require":[req]}]}}).to_string()
    };
    // A rule stored before check contexts existed still reads, unchanged.
    let old = rules(serde_json::json!({"type":"check","name":"ci"}));
    let doc = Document::parse(&old, &id).unwrap();
    let Body::Rules { rules: parsed } = &doc.body else {
        panic!()
    };
    assert_eq!(
        parsed[0].require[0],
        Requirement::Check {
            name: "ci".into(),
            context: CheckContext::Commit,
            producer: None
        }
    );
    assert_eq!(
        serde_json::to_value(&doc).unwrap(),
        serde_json::from_str::<serde_json::Value>(&old).unwrap()
    );
    let key = "e".repeat(64);
    for context in ["commit", "target", "merge"] {
        let req = serde_json::json!({"type":"check","name":"ci","context":context,"producer":key});
        assert!(Document::parse(&rules(req), &id).is_ok(), "{context}");
    }
    for req in [
        serde_json::json!({"type":"check","name":"ci","context":"branch"}),
        serde_json::json!({"type":"check","name":"ci","producer":"E".repeat(64)}),
        serde_json::json!({"type":"check","name":"ci","producer":"e".repeat(63)}),
        serde_json::json!({"type":"check","name":"ci","producers":[key]}),
    ] {
        assert!(Document::parse(&rules(req.clone()), &id).is_err(), "{req}");
    }
}

#[test]
fn repository_coordinates_match_safe_repository_names() {
    for name in ["repo", "a.b", "a-b_1"] {
        assert!(format!("30617:{}:{name}", "a".repeat(64))
            .parse::<RepoCoordinate>()
            .is_ok());
    }
    for name in ["", ".hidden", "a..b", "../x", "a:b", "a/b"] {
        assert!(format!("30617:{}:{name}", "a".repeat(64))
            .parse::<RepoCoordinate>()
            .is_err());
    }
}

#[test]
fn commands_cannot_author_unsupported_requirements() {
    let id = format!("rules:30617:{}:repo", "a".repeat(64));
    let rules = |req: serde_json::Value| {
        serde_json::json!({"version":1,"body":{"type":"rules","rules":[{"id":"r","refs":["refs/heads/**"],"labels":{},"require":[req]}]}}).to_string()
    };
    let with = |content: &str| {
        let mut t = tags();
        t[1] = Tag::parse(["d", &id]).unwrap();
        signed(t, content)
    };
    for (req, reason) in [
        (serde_json::json!({"type":"codeowners"}), "codeowners"),
        (
            serde_json::json!({"type":"review","count":1,"group":"00000000-0000-0000-0000-000000000002"}),
            "group review",
        ),
    ] {
        let content = rules(req);
        // A stored head that names one still reads, and denies at the land.
        assert!(Document::parse(&content, &id.parse().unwrap()).is_ok());
        let refused = Command::parse(&with(&content)).unwrap_err();
        assert!(refused.contains(reason), "{refused}");
        assert!(command_builder(
            Uuid::nil(),
            &id.parse().unwrap(),
            &ExpectedHead::Absent,
            &content
        )
        .is_err());
    }
    let plain = rules(serde_json::json!({"type":"review","count":1,"group":null}));
    assert!(Command::parse(&with(&plain)).is_ok());
}

// docs/nips/NIP-GG.md is the wire contract clients build against. Every kind
// and every tagged variant must appear there, and the matches are exhaustive,
// so a new variant does not compile until it is listed here and in the NIP.
#[test]
fn nip_gg_names_every_kind_and_wire_variant() {
    use crate::kind::{KIND_GIT_EVIDENCE, KIND_GIT_GRANT, KIND_GOVERNANCE_STATE};
    let nip = include_str!("../../../../docs/nips/NIP-GG.md");
    for kind in [
        KIND_GOVERNANCE_COMMAND,
        KIND_GIT_EVIDENCE,
        KIND_GIT_GRANT,
        KIND_GOVERNANCE_STATE,
    ] {
        assert!(nip.contains(&format!("`kind:{kind}`")), "kind {kind}");
    }
    let requirements = [
        Requirement::AdminPush,
        Requirement::NoForce,
        Requirement::NoDelete,
        Requirement::Review {
            count: 1,
            group: None,
        },
        Requirement::FreshTarget { required: true },
        Requirement::Check {
            name: "c".into(),
            context: CheckContext::Target,
            producer: Some("e".repeat(64)),
        },
        Requirement::Codeowners,
        Requirement::SignedCommits,
    ];
    for r in &requirements {
        match r {
            Requirement::AdminPush
            | Requirement::NoForce
            | Requirement::NoDelete
            | Requirement::Review { .. }
            | Requirement::FreshTarget { .. }
            | Requirement::Check { .. }
            | Requirement::Codeowners
            | Requirement::SignedCommits => {}
        }
    }
    let bodies = [
        Body::Floor {
            rules: vec![],
            labels: Default::default(),
            max_grant_seconds: 1,
        },
        Body::Trusted {
            checks: Default::default(),
        },
        Body::Labels {
            values: Default::default(),
        },
        Body::Rules { rules: vec![] },
        Body::Bind {
            channel: Uuid::nil(),
        },
    ];
    for b in &bodies {
        match b {
            Body::Floor { .. }
            | Body::Trusted { .. }
            | Body::Labels { .. }
            | Body::Rules { .. }
            | Body::Bind { .. } => {}
        }
    }
    let evidence = [
        EvidenceBody::Approval { approved: true },
        EvidenceBody::Check {
            name: "c".into(),
            passed: true,
        },
        EvidenceBody::CheckRun {
            name: "c".into(),
            run: 1,
            status: CheckStatus::Passed,
        },
    ];
    for e in &evidence {
        match e {
            EvidenceBody::Approval { .. }
            | EvidenceBody::Check { .. }
            | EvidenceBody::CheckRun { .. } => {}
        }
    }
    let tag = |v: serde_json::Value| format!("\"type\":\"{}\"", v["type"].as_str().unwrap());
    let tags = requirements
        .iter()
        .map(|r| tag(serde_json::to_value(r).unwrap()))
        .chain(bodies.iter().map(|b| tag(serde_json::to_value(b).unwrap())))
        .chain(
            evidence
                .iter()
                .map(|e| tag(serde_json::to_value(e).unwrap())),
        );
    for t in tags {
        assert!(nip.contains(&t), "NIP-GG does not name {t}");
    }
    // A client must not read a cut grant list as complete.
    assert!(
        nip.contains(r#""truncated":false}"#),
        "git_grants truncated"
    );
    for level in [GrantAction::Read, GrantAction::Push, GrantAction::Manage] {
        let name = serde_json::to_value(level).unwrap();
        assert!(
            nip.contains(&format!("`{}`", name.as_str().unwrap())),
            "{name}"
        );
    }
    for d in [
        "`floor`",
        "`trusted`",
        "`labels:<repo>`",
        "`rules:<repo>`",
        "`bind:<repo>`",
    ] {
        assert!(nip.contains(d), "{d}");
    }
    assert!(
        nip.contains(r#""max_grant""#),
        "NIP-GG does not name max_grant"
    );
}

#[test]
fn label_max_grant_validates_preserves_legacy_bytes_and_takes_strictest_ceiling() {
    let legacy = r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{"tier":{"values":["core","prod"],"default":"core"}},"max_grant_seconds":3600}}"#;
    let parsed = Document::parse(legacy, &DocumentId::Floor).expect("legacy floor parses");
    assert_eq!(
        serde_json::to_string(&parsed).unwrap(),
        legacy,
        "empty max_grant must not alter legacy serialized bytes"
    );

    let capped = serde_json::json!({
        "version": 1,
        "body": {
            "type": "floor",
            "rules": [],
            "labels": {
                "tier": {
                    "values": ["core", "prod"],
                    "default": "prod",
                    "max_grant": {"prod": "push", "core": "manage"}
                },
                "sensitivity": {
                    "values": ["low", "high"],
                    "default": "low",
                    "max_grant": {"high": "read"}
                }
            },
            "max_grant_seconds": 3600
        }
    });
    let doc = Document::parse(&capped.to_string(), &DocumentId::Floor).expect("capped floor");
    let Body::Floor {
        labels: floor_labels,
        ..
    } = doc.body
    else {
        panic!("expected floor");
    };

    // Absent repo labels head: floor defaults apply (tier=prod -> Push, sensitivity=low -> none).
    let defaulted = effective_labels(&floor_labels, None);
    assert_eq!(
        delegation_ceiling(&floor_labels, &defaulted),
        Some(GrantAction::Push)
    );

    // Multiple capped labels: strictest (minimum) ceiling wins.
    let multi = std::collections::BTreeMap::from([
        ("tier".into(), "prod".into()),
        ("sensitivity".into(), "high".into()),
    ]);
    assert_eq!(
        delegation_ceiling(
            &floor_labels,
            &effective_labels(&floor_labels, Some(&multi))
        ),
        Some(GrantAction::Read)
    );

    // Uncapped label combination returns None.
    let uncapped = std::collections::BTreeMap::from([("sensitivity".into(), "low".into())]);
    assert_eq!(
        delegation_ceiling(
            &floor_labels,
            &effective_labels(&floor_labels, Some(&uncapped))
        ),
        None
    );

    // Reject max_grant key outside label values.
    let bad_key = serde_json::json!({
        "version": 1,
        "body": {
            "type": "floor",
            "rules": [],
            "labels": {
                "tier": {
                    "values": ["core"],
                    "default": null,
                    "max_grant": {"prod": "read"}
                }
            },
            "max_grant_seconds": 3600
        }
    });
    assert!(Document::parse(&bad_key.to_string(), &DocumentId::Floor)
        .unwrap_err()
        .contains("outside enum"));

    // Reject unknown grant level.
    let mut bad_level = serde_json::json!({
        "version": 1,
        "body": {
            "type": "floor",
            "rules": [],
            "labels": {
                "tier": {
                    "values": ["core"],
                    "default": null,
                    "max_grant": {"core": "none"}
                }
            },
            "max_grant_seconds": 3600
        }
    });
    assert!(Document::parse(&bad_level.to_string(), &DocumentId::Floor).is_err());

    // A unit variant encoded as an object is not a NIP-GG grant string.
    bad_level["body"]["labels"]["tier"]["max_grant"]["core"] = serde_json::json!({"read": null});
    assert!(Document::parse(&bad_level.to_string(), &DocumentId::Floor).is_err());

    // Reject duplicate keys inside max_grant.
    let dup = r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{"tier":{"values":["core"],"default":null,"max_grant":{"core":"read","core":"push"}}},"max_grant_seconds":3600}}"#;
    assert!(Document::parse(dup, &DocumentId::Floor).is_err());
}
