//! Every mutating route declares an action, and so a policy.

use super::{Action, ActionPolicy, Kind};

/// The actions a mutating route performs. A new mutating route fails
/// `every_mutating_route_has_a_policy` until it is listed here.
fn route_actions(method: &str, path: &str) -> Option<&'static [Action]> {
    use Action::*;
    Some(match (method, path) {
        // Admin host, relative to /api/admin/v1.
        ("POST", "/reports/{id}/resolve") => &[ReportResolve],
        ("POST", "/reports/{id}/reopen") => &[ReportReopen],
        ("POST", "/reports/{id}/cancel") => &[ReportCancel],
        ("PATCH", "/feedback/{id}") => &[FeedbackStatus],
        ("PUT", "/operators/{pubkey}") => &[RosterUpsert],
        ("DELETE", "/operators/{pubkey}") => &[RosterRemove],
        ("PUT", "/migration-write-limit") => &[MigrationWriteLimit],
        ("PUT", "/agents/{pubkey}/rate-tier") => &[AgentRateTier],
        ("POST", "/backfills/{id}/{action}") => &[
            BackfillStart,
            BackfillPause,
            BackfillResume,
            BackfillRetry,
            BackfillValidate,
        ],
        ("DELETE", "/members/{pubkey}/ban") => &[MemberUnban],
        ("DELETE", "/members/{pubkey}/timeout") => &[MemberUntimeout],
        ("POST", "/members/{pubkey}/ban") => &[MemberBan],
        ("POST", "/members/{pubkey}/timeout") => &[MemberTimeout],
        ("POST", "/events/{id}/delete") => &[EventDelete],
        ("POST", "/commands/{id}/{action}") => &[CommandPropose, CommandApprove, CommandCancel],
        // Operator origin.
        ("POST", "/operator/commands/{id}/{action}") => {
            &[CommandPropose, CommandApprove, CommandCancel]
        }
        ("POST", "/operator/communities") => {
            &[ProvisionCreateOnly, ProvisionOwnerRotation, ProvisionLegacy]
        }
        ("POST", "/operator/listener/pubkeys") => &[ListenerRegister],
        ("DELETE", "/operator/listener/pubkeys") => &[ListenerRemove],
        ("POST", "/operator/communities/archive") => &[CommunityArchive],
        ("POST", "/operator/communities/unarchive") => &[CommunityUnarchive],
        ("POST", "/operator/communities/delete") => &[DeletionIntake],
        ("POST", "/operator/communities/nip-fi-policy") => &[NipFiPolicy],
        ("POST", "/operator/communities/membership-policy") => &[MembershipPolicy],
        ("POST", "/operator/communities/transfer") => &[CommunityTransfer],
        ("POST", "/operator/communities/invites") => &[InviteMint],
        ("POST", "/operator/communities/members") => &[MemberWrite],
        _ => return None,
    })
}

/// `(method, path)` for every mutating registration in `source`, limited to
/// paths starting with `prefix`.
fn mutating_routes(source: &str, prefix: &str) -> Vec<(String, String)> {
    let mut routes = Vec::new();
    for chunk in source.split(".route(").skip(1) {
        let Some(open) = chunk.find('"') else {
            continue;
        };
        let rest = &chunk[open + 1..];
        let path = &rest[..rest.find('"').unwrap()];
        if !path.starts_with(prefix) {
            continue;
        }
        // The handler expression ends where the next builder call starts.
        let handlers = &rest[..rest.find("\n        .").unwrap_or(rest.len())];
        for (token, method) in [
            ("post(", "POST"),
            ("put(", "PUT"),
            ("patch(", "PATCH"),
            ("delete(", "DELETE"),
        ] {
            let called = handlers.match_indices(token).any(|(at, _)| {
                at == 0
                    || !handlers.as_bytes()[at - 1].is_ascii_alphanumeric()
                        && handlers.as_bytes()[at - 1] != b'_'
            });
            if called {
                routes.push((method.to_string(), path.to_string()));
            }
        }
    }
    routes
}

#[test]
fn every_mutating_route_has_a_policy() {
    let admin = include_str!("../admin/mod.rs");
    let start = admin.find("pub fn router(").unwrap();
    let admin = &admin[start..start + admin[start..].find("\n}\n").unwrap()];
    let mut routes = mutating_routes(admin, "/");
    let admin_count = routes.len();
    routes.extend(mutating_routes(
        include_str!("../../router.rs"),
        "/operator/",
    ));
    assert!(admin_count >= 15, "parsed only {admin_count} admin routes");
    assert!(
        routes.len() - admin_count >= 12,
        "parsed too few operator routes"
    );
    let missing: Vec<_> = routes
        .iter()
        .filter(|(method, path)| route_actions(method, path).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "mutating routes without a policy: {missing:?}"
    );
    // Calling policy() proves the match is exhaustive for each listed action.
    for (method, path) in &routes {
        for action in route_actions(method, path).unwrap() {
            let _ = action.policy();
        }
    }
}

#[test]
fn every_command_kind_needs_operators_except_the_framework() {
    for kind in Kind::ALL {
        assert_eq!(
            kind.action().policy(),
            ActionPolicy::Operators,
            "{}",
            kind.as_str()
        );
    }
}

#[test]
fn direct_operators_routes_are_the_planned_set() {
    use Action::*;
    for action in [
        RosterUpsert,
        RosterRemove,
        BackfillStart,
        NipFiPolicy,
        MembershipPolicy,
        CommunityTransfer,
        ProvisionOwnerRotation,
    ] {
        assert_eq!(action.policy(), ActionPolicy::Operators, "{action:?}");
    }
    for action in [
        BackfillPause,
        BackfillResume,
        BackfillRetry,
        BackfillValidate,
        ProvisionCreateOnly,
        CommunityArchive,
        CommunityUnarchive,
        DeletionIntake,
        InviteMint,
        MemberWrite,
        ListenerRegister,
        ListenerRemove,
        CommandCancel,
        MemberBan,
        EventDelete,
    ] {
        assert_eq!(action.policy(), ActionPolicy::Single, "{action:?}");
    }
}
