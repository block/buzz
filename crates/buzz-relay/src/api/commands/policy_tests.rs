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
        ("POST", "/channel-owners") => &[ChannelOwnerGrant],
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
        ("POST", "/operator/communities/nip-fi-allowlist") => &[NipFiAllowlist],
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
        NipFiAllowlist,
        MembershipPolicy,
        CommunityTransfer,
        ProvisionOwnerRotation,
        ChannelOwnerGrant,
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

/// The handler a route registration names for `method` on `path`: the last
/// path segment of the function passed to `post(`, `put(`, and so on.
fn handler_for(source: &str, method: &str, path: &str) -> Option<String> {
    let token = format!("{}(", method.to_ascii_lowercase());
    for chunk in source.split(".route(").skip(1) {
        let Some(open) = chunk.find('"') else {
            continue;
        };
        let rest = &chunk[open + 1..];
        if rest.split('"').next() != Some(path) {
            continue;
        }
        let handlers = &rest[..rest.find("\n        .").unwrap_or(rest.len())];
        let Some((at, _)) = handlers.match_indices(&token).find(|(at, _)| {
            *at == 0 || {
                let before = handlers.as_bytes()[at - 1];
                !before.is_ascii_alphanumeric() && before != b'_'
            }
        }) else {
            continue;
        };
        let call = &handlers[at + token.len()..];
        let name = &call[..call.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))?];
        return Some(name.rsplit("::").next()?.to_string());
    }
    None
}

/// The body of `async fn name(` in `sources`, up to its closing brace.
fn handler_body<'a>(sources: &[&'a str], name: &str) -> Option<&'a str> {
    let signature = format!("async fn {name}(");
    sources.iter().find_map(|source| {
        let start = source.find(&signature)?;
        let body = &source[start..];
        Some(&body[..body.find("\n}\n")?])
    })
}

/// Every direct route that performs an `Operators` action runs the
/// dual-control gate for that action in its handler: listing the route is
/// not enough, the handler must call it.
#[test]
fn every_operators_handler_calls_the_gate() {
    let admin = include_str!("../admin/mod.rs");
    let operator_router = include_str!("../../router.rs");
    let sources = [
        admin,
        include_str!("../admin/backfills.rs"),
        include_str!("../admin/channel_owner.rs"),
        include_str!("../operator.rs"),
        include_str!("../operator/community_policy.rs"),
        include_str!("../operator/membership_policy.rs"),
        include_str!("../operator/nip_fi_allowlist.rs"),
        include_str!("../../handlers/community_provisioning.rs"),
    ];
    let start = admin.find("pub fn router(").unwrap();
    let admin_router = &admin[start..start + admin[start..].find("\n}\n").unwrap()];
    let mut checked = 0;
    for (router, prefix) in [(admin_router, "/"), (operator_router, "/operator/")] {
        for (method, path) in mutating_routes(router, prefix) {
            let actions = route_actions(&method, &path).unwrap();
            let gated: Vec<_> = actions
                .iter()
                .filter(|action| action.policy() == ActionPolicy::Operators)
                .collect();
            if gated.is_empty() {
                continue;
            }
            let name = handler_for(router, &method, &path)
                .unwrap_or_else(|| panic!("no handler for {method} {path}"));
            let body = handler_body(&sources, &name)
                .unwrap_or_else(|| panic!("no body for handler {name} of {method} {path}"));
            for action in gated {
                if *action == Action::ProvisionOwnerRotation {
                    // Refused inside the owner write's transaction; the
                    // handler delegates to the provisioning handler.
                    let inner = handler_body(&sources[5..], "provision_community").unwrap();
                    assert!(
                        body.contains("community_provisioning::provision_community")
                            && inner.contains("ProvisionOwnerResult::DualControlRequired"),
                        "{method} {path} does not refuse owner rotation in mode 2"
                    );
                } else {
                    let marker = format!("Action::{action:?}");
                    assert!(
                        body.contains("require_single(") && body.contains(&marker),
                        "{name} ({method} {path}) does not gate {marker}"
                    );
                }
                checked += 1;
            }
        }
    }
    assert!(checked >= 7, "checked only {checked} gated actions");
}

/// A direct write the store refuses under the mode lock answers exactly as
/// the early gate does, on both hosts.
#[tokio::test]
async fn in_transaction_refusal_matches_the_early_gate_on_both_hosts() {
    use axum::response::IntoResponse;
    async fn body(
        response: axum::response::Response,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        value["error"]["requestId"] = serde_json::Value::Null;
        (status, value)
    }
    let early = body(crate::api::admin::error::nested(
        super::dual_control_required(),
    ))
    .await;
    let in_tx =
        body(crate::api::admin::error::ApiError::dual_control_required().into_response()).await;
    assert_eq!(early, in_tx);
    assert_eq!(early.0, axum::http::StatusCode::CONFLICT);
    assert_eq!(early.1["error"]["code"], "dual_control_required");
    let (status, flat) = super::dual_control_required();
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert_eq!(flat.0["code"], "dual_control_required");
    assert_eq!(flat.0["error"], super::DUAL_CONTROL_REQUIRED);
}
