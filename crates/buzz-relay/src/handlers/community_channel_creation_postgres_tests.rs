//! Postgres-backed tests for the kind:9037 channel creation policy: who may
//! make a shared channel, and the races with grant and policy changes.

use std::sync::Arc;

use buzz_core::TenantContext;
use buzz_db::Scope;
use nostr::Keys;
use uuid::Uuid;

use crate::handlers::community_grants_postgres_tests::{
    create, lock_membership_list, seed, set_grant, sign, strs, try_create,
};
use crate::handlers::group_state_postgres_tests::{
    community, edit_channel, http_auth, state, try_make_group,
};
use crate::handlers::ingest::ingest_event;
use crate::handlers::relay_admin::handle_relay_admin_event;
use crate::handlers::side_effects::{handle_side_effects, persist_put_user, validate_put_user};
use crate::state::AppState;
async fn set_creation(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    policy: &str,
) -> Result<(), String> {
    let event = sign(
        actor,
        buzz_core::kind::RELAY_ADMIN_SET_COMMUNITY_SETTINGS,
        vec![strs(&["channel_creation", policy])],
    );
    handle_relay_admin_event(tenant, state, &event)
        .await
        .map_err(|e| format!("{e:?}"))
}

async fn put_user(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    channel_id: Uuid,
    target: &Keys,
    role: &str,
) -> Result<(), String> {
    let event = sign(
        actor,
        9000,
        vec![
            strs(&["h", &channel_id.to_string()]),
            strs(&["p", &target.public_key().to_hex(), role]),
        ],
    );
    match ingest_event(state, tenant, event, http_auth(actor)).await {
        Ok(result) if result.accepted => Ok(()),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

async fn link_agent(state: &AppState, tenant: &TenantContext, agent: &Keys, owner: &Keys) {
    state
        .db
        .ensure_user(
            buzz_db::Scope::Home(tenant.community()),
            agent.public_key().as_bytes(),
        )
        .await
        .expect("ensure agent");
    assert!(state
        .db
        .set_agent_owner(
            buzz_db::Scope::Home(tenant.community()),
            agent.public_key().as_bytes(),
            owner.public_key().as_bytes(),
        )
        .await
        .expect("link agent"));
}

fn is_refusal(result: &Result<impl std::fmt::Debug, String>) -> bool {
    matches!(result, Err(message) if message.contains("restricted: only community owners, admins and maintainers may create shared channels"))
}

/// The default policy keeps every member's creation rights. Under
/// `maintainers` an ordinary member may still make DMs and personal private
/// channels (alone, or with their own agents), but not an open channel or one
/// that starts with another person, member or guest. Maintainers and admins
/// may. The policy is per community.
/// Mutation: drop the creation-policy check from `create_channel_with_event` →
/// the member's open channel is created → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn restricted_creation_allows_only_personal_channels_for_members() {
    let state = state().await;
    let a = community(&state, "creation-a").await;
    let b = community(&state, "creation-b").await;
    let (admin, maintainer, member, friend, agent) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    for tenant in [&a, &b] {
        seed(&state, tenant, &admin, "admin").await;
        seed(&state, tenant, &maintainer, "member").await;
        seed(&state, tenant, &member, "member").await;
        seed(&state, tenant, &friend, "member").await;
    }
    link_agent(&state, &a, &agent, &member).await;
    set_grant(&state, &a, &admin, &maintainer, "maintainer", true)
        .await
        .expect("appoint");

    create(&state, &a, &member, &[])
        .await
        .expect("default policy: members create open channels");
    assert!(set_creation(&state, &a, &member, "maintainers")
        .await
        .is_err());
    set_creation(&state, &a, &admin, "maintainers")
        .await
        .expect("admin restricts");

    let friend_hex = friend.public_key().to_hex();
    let agent_hex = agent.public_key().to_hex();
    assert!(is_refusal(&create(&state, &a, &member, &[]).await));
    assert!(is_refusal(
        &create(
            &state,
            &a,
            &member,
            &[&["visibility", "private"], &["p", &friend_hex]]
        )
        .await
    ));
    create(
        &state,
        &a,
        &member,
        &[&["visibility", "private"], &["t", "buzz.solo"]],
    )
    .await
    .expect("a Solo");
    create(
        &state,
        &a,
        &member,
        &[&["visibility", "private"], &["p", &agent_hex]],
    )
    .await
    .expect("a private channel with the member's own agent");
    let dm = create(
        &state,
        &a,
        &member,
        &[&["channel_type", "dm"], &["p", &friend_hex]],
    )
    .await
    .expect("a DM");
    assert_eq!(
        state
            .db
            .get_channel_for_event_write(Scope::Channel(a.community(), dm))
            .await
            .expect("DM row")
            .visibility,
        "private"
    );
    assert!(is_refusal(
        &create(
            &state,
            &a,
            &member,
            &[
                &["channel_type", "dm"],
                &["visibility", "open"],
                &["p", &friend_hex]
            ],
        )
        .await
    ));
    create(&state, &a, &maintainer, &[])
        .await
        .expect("maintainer");
    create(&state, &a, &admin, &[]).await.expect("admin");

    // The same channel UUID and pubkey in another community follow that
    // community's default policy.
    let shared_id = Uuid::new_v4();
    assert!(is_refusal(
        &try_create(&state, &a, &member, shared_id, &[]).await
    ));
    try_create(&state, &b, &member, shared_id, &[])
        .await
        .expect("community B keeps member creation");
}

/// A group is open by default, so under `maintainers` only owners, admins
/// and maintainers may create one; the default policy lets any member.
/// Mutation: skip the policy for `channel_type: group` creates → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn restricted_creation_holds_group_creates() {
    let state = state().await;
    let tenant = community(&state, "creation-groups").await;
    let (admin, maintainer, member, friend) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    seed(&state, &tenant, &admin, "admin").await;
    for keys in [&maintainer, &member, &friend] {
        seed(&state, &tenant, keys, "member").await;
    }
    set_grant(&state, &tenant, &admin, &maintainer, "maintainer", true)
        .await
        .expect("appoint");
    let name = || format!("group-{}", Uuid::new_v4().simple());

    try_make_group(&state, &tenant, &member, &name(), &[&friend])
        .await
        .expect("default policy: members create groups");
    set_creation(&state, &tenant, &admin, "maintainers")
        .await
        .expect("admin restricts");

    assert!(is_refusal(
        &try_make_group(&state, &tenant, &member, &name(), &[&friend]).await
    ));
    assert!(is_refusal(
        &try_make_group(&state, &tenant, &member, &name(), &[]).await
    ));
    try_make_group(&state, &tenant, &maintainer, &name(), &[&friend])
        .await
        .expect("maintainer");
    try_make_group(&state, &tenant, &admin, &name(), &[&friend])
        .await
        .expect("admin");
}

/// Under `maintainers`, a personal channel turns shared when it is opened or
/// admits its first outside reader, guest included; both are refused for an
/// ordinary member and allowed for a maintainer. Relabelling a Solo stays
/// allowed, and a channel already shared before the restriction keeps its
/// membership changes.
/// Mutations: drop the visibility check from `apply_channel_metadata_event`
/// or the conversion check from `put_members_with_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn restricted_creation_gates_converting_personal_channels() {
    let state = state().await;
    let tenant = community(&state, "conversion").await;
    let (owner, maintainer, member, friend, other) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &maintainer, "member").await;
    for keys in [&member, &friend, &other] {
        seed(&state, &tenant, keys, "member").await;
    }
    set_grant(&state, &tenant, &owner, &maintainer, "maintainer", true)
        .await
        .expect("appoint");
    let already_shared = create(
        &state,
        &tenant,
        &member,
        &[
            &["visibility", "private"],
            &["p", &friend.public_key().to_hex()],
        ],
    )
    .await
    .expect("shared before the restriction");
    set_creation(&state, &tenant, &owner, "maintainers")
        .await
        .expect("restrict");

    let solo = create(
        &state,
        &tenant,
        &member,
        &[&["visibility", "private"], &["t", "buzz.solo"]],
    )
    .await
    .expect("Solo");
    edit_channel(&state, &tenant, &member, solo, &[&["t", "project"]])
        .await
        .expect("relabel a Solo with no other reader");
    assert!(is_refusal(
        &edit_channel(&state, &tenant, &member, solo, &[&["visibility", "open"]]).await
    ));
    for role in ["member", "guest"] {
        assert!(is_refusal(
            &put_user(&state, &tenant, &member, solo, &friend, role).await
        ));
    }
    assert!(state
        .db
        .get_member_role(
            Scope::Channel(tenant.community(), solo),
            &friend.public_key().to_bytes()
        )
        .await
        .expect("role")
        .is_none());

    put_user(&state, &tenant, &member, already_shared, &other, "member")
        .await
        .expect("an already shared channel keeps membership changes");

    let maintainers_solo = create(&state, &tenant, &maintainer, &[&["visibility", "private"]])
        .await
        .expect("maintainer's private channel");
    put_user(
        &state,
        &tenant,
        &maintainer,
        maintainers_solo,
        &friend,
        "guest",
    )
    .await
    .expect("a maintainer may share");
    let maintainers_other = create(&state, &tenant, &maintainer, &[&["visibility", "private"]])
        .await
        .expect("maintainer's second private channel");
    edit_channel(
        &state,
        &tenant,
        &maintainer,
        maintainers_other,
        &[&["visibility", "open"]],
    )
    .await
    .expect("a maintainer may open");

    let private_ephemeral = &[&["visibility", "private"][..], &["ttl", "3600"][..]];
    let personal = create(&state, &tenant, &member, private_ephemeral)
        .await
        .expect("personal ephemeral channel");
    edit_channel(&state, &tenant, &member, personal, &[&["ttl", ""]])
        .await
        .expect("personal channels may become permanent");

    let friend_hex = friend.public_key().to_hex();
    let dm = create(
        &state,
        &tenant,
        &member,
        &[
            &["channel_type", "dm"],
            &["p", &friend_hex],
            &["ttl", "3600"],
        ],
    )
    .await
    .expect("private ephemeral DM");
    let dm_scope = Scope::Channel(tenant.community(), dm);
    assert_eq!(
        state
            .db
            .get_channel(dm_scope.clone())
            .await
            .expect("DM")
            .ttl_seconds,
        Some(3600)
    );
    edit_channel(&state, &tenant, &member, dm, &[&["ttl", ""]])
        .await
        .expect("a private DM may become permanent");
    let dm_row = state.db.get_channel(dm_scope).await.expect("DM");
    assert_eq!(dm_row.visibility, "private");
    assert_eq!(dm_row.ttl_seconds, None);

    let shared = create(&state, &tenant, &member, private_ephemeral)
        .await
        .expect("ephemeral backing channel");
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .expect("begin huddle membership fixture");
    let mut membership = buzz_db::channel_members::lock_channel_memberships_in_transaction(
        &mut tx,
        &[personal, shared],
    )
    .await
    .expect("lock huddle membership");
    assert!(!membership
        .is_ephemeral(personal)
        .await
        .expect("personal lifetime"));
    assert!(membership
        .is_ephemeral(shared)
        .await
        .expect("huddle lifetime"));
    membership
        .insert_auto_membership(
            shared,
            friend.public_key().as_bytes(),
            member.public_key().as_bytes(),
        )
        .await
        .expect("add parent-authorized huddle participant");
    tx.commit().await.expect("commit huddle membership fixture");

    assert!(is_refusal(
        &edit_channel(&state, &tenant, &member, shared, &[&["ttl", ""]]).await
    ));
    let scope = Scope::Channel(tenant.community(), shared);
    assert!(state
        .db
        .get_channel(scope.clone())
        .await
        .expect("channel")
        .ttl_seconds
        .is_some());

    set_grant(&state, &tenant, &owner, &member, "maintainer", true)
        .await
        .expect("appoint the backing channel owner");
    edit_channel(&state, &tenant, &member, shared, &[&["ttl", ""]])
        .await
        .expect("a maintainer may keep the channel");
    assert!(state
        .db
        .get_channel(scope)
        .await
        .expect("channel")
        .ttl_seconds
        .is_none());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_outside_add_does_not_block_a_personal_role_change() {
    let state = state().await;
    let tenant = community(&state, "conversion-batch").await;
    let (owner, member, agent, outsider) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    seed(&state, &tenant, &owner, "owner").await;
    for keys in [&member, &agent, &outsider] {
        seed(&state, &tenant, keys, "member").await;
    }
    link_agent(&state, &tenant, &agent, &member).await;
    set_creation(&state, &tenant, &owner, "maintainers")
        .await
        .expect("restrict");
    for (archive_before_write, expected_refusal) in [
        (true, "archived"),
        (false, "only community owners, admins and maintainers"),
    ] {
        let channel = create(
            &state,
            &tenant,
            &member,
            &[
                &["visibility", "private"],
                &["p", &agent.public_key().to_hex()],
            ],
        )
        .await
        .expect("create personal channel");
        let event = sign(
            &member,
            9000,
            vec![
                strs(&["h", &channel.to_string()]),
                strs(&["p", &agent.public_key().to_hex(), "guest"]),
                strs(&["p", &outsider.public_key().to_hex(), "member"]),
            ],
        );
        let validated = validate_put_user(&tenant, &event, &state)
            .await
            .expect("validate membership targets");
        if archive_before_write {
            state
                .db
                .archive_channel(Scope::Channel(tenant.community(), channel))
                .await
                .expect("archive before the write");
        }
        let (_, inserted, report) = persist_put_user(&tenant, &event, &state, validated, None)
            .await
            .expect("apply the valid role change");
        assert!(inserted);
        assert!(report.contains(expected_refusal), "{report}");
        assert_eq!(
            state
                .db
                .get_member_role(
                    Scope::Channel(tenant.community(), channel),
                    agent.public_key().as_bytes()
                )
                .await
                .expect("agent role")
                .as_deref(),
            Some("guest")
        );
        assert!(state
            .db
            .get_member_role(
                Scope::Channel(tenant.community(), channel),
                outsider.public_key().as_bytes()
            )
            .await
            .expect("outsider role")
            .is_none());
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn personal_retry_uses_the_roster_after_refusing_an_outside_add() {
    let state = state().await;
    let tenant = community(&state, "conversion-batch-roles").await;
    let owner = Keys::generate();
    let member = Keys::generate();
    let agent = Keys::generate();
    let opted_out_agent = Keys::generate();
    let outsider = Keys::generate();
    seed(&state, &tenant, &owner, "owner").await;
    for keys in [&member, &agent, &opted_out_agent, &outsider] {
        seed(&state, &tenant, keys, "member").await;
    }
    for keys in [&agent, &opted_out_agent] {
        link_agent(&state, &tenant, keys, &member).await;
    }
    set_creation(&state, &tenant, &owner, "maintainers")
        .await
        .expect("restrict");
    let channel = create(
        &state,
        &tenant,
        &member,
        &[
            &["visibility", "private"],
            &["p", &agent.public_key().to_hex()],
            &["p", &opted_out_agent.public_key().to_hex()],
        ],
    )
    .await
    .expect("create personal channel");
    state
        .db
        .set_channel_add_policy(
            Scope::Home(tenant.community()),
            opted_out_agent.public_key().as_bytes(),
            "nobody",
        )
        .await
        .expect("set agent's add policy");

    let event = sign(
        &member,
        9000,
        vec![
            strs(&["h", &channel.to_string()]),
            strs(&["p", &outsider.public_key().to_hex(), "owner"]),
            strs(&["p", &member.public_key().to_hex(), "member"]),
            strs(&["p", &agent.public_key().to_hex(), "admin"]),
            strs(&["p", &opted_out_agent.public_key().to_hex(), "admin"]),
        ],
    );
    let result = ingest_event(&state, &tenant, event, http_auth(&member))
        .await
        .expect("apply the eligible agent role change");
    assert!(result.accepted, "{}", result.message);
    let report: serde_json::Value = serde_json::from_str(
        result
            .message
            .strip_prefix("members: ")
            .expect("batch report"),
    )
    .expect("JSON report");
    assert_eq!(
        report["updated"],
        serde_json::json!([agent.public_key().to_hex()])
    );
    for (target, reason) in [
        (&outsider, "only community owners, admins and maintainers"),
        (&member, "cannot demote the last owner"),
        (&opted_out_agent, "policy:nobody"),
    ] {
        assert!(
            report["rejected"]
                .as_array()
                .expect("refusals")
                .iter()
                .any(|entry| {
                    entry["reason"]
                        .as_str()
                        .is_some_and(|text| text.contains(reason))
                        && entry["pubkeys"] == serde_json::json!([target.public_key().to_hex()])
                }),
            "{report}"
        );
    }
    for (target, expected) in [
        (&outsider, None),
        (&member, Some("owner")),
        (&agent, Some("admin")),
        (&opted_out_agent, Some("member")),
    ] {
        let role = state
            .db
            .get_member_role(
                Scope::Channel(tenant.community(), channel),
                target.public_key().as_bytes(),
            )
            .await
            .expect("read effective role");
        assert_eq!(role.as_deref(), expected);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn creation_rejections_keep_the_client_error_and_target_report() {
    let state = state().await;
    let tenant = community(&state, "creation-rejections").await;
    let owner = Keys::generate();
    let actor = Keys::generate();
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &actor, "member").await;
    let people: Vec<_> = (0..9).map(|_| Keys::generate()).collect();
    for person in &people {
        seed(&state, &tenant, person, "member").await;
    }
    set_creation(&state, &tenant, &owner, "maintainers")
        .await
        .expect("restrict");
    let personal = create(&state, &tenant, &actor, &[&["visibility", "private"]])
        .await
        .expect("personal channel");
    let put = sign(
        &actor,
        9000,
        [
            strs(&["h", &personal.to_string()]),
            strs(&["p", &people[0].public_key().to_hex(), "member"]),
            strs(&["p", &people[1].public_key().to_hex(), "member"]),
        ]
        .into(),
    );
    let Err(refusal) = ingest_event(&state, &tenant, put, http_auth(&actor)).await else {
        panic!("sharing must be refused");
    };
    assert!(
        matches!(
            refusal,
            crate::handlers::ingest::IngestError::Rejected(ref message)
                if message.starts_with("restricted: members: ")
                    && message.contains(&people[0].public_key().to_hex())
                    && message.contains(&people[1].public_key().to_hex())
        ),
        "{refusal:?}"
    );

    let mut tags = vec![
        strs(&["h", &Uuid::new_v4().to_string()]),
        strs(&["name", "size-limit-dm"]),
        strs(&["channel_type", "dm"]),
    ];
    tags.extend(
        people
            .iter()
            .map(|person| strs(&["p", &person.public_key().to_hex()])),
    );
    let oversized = sign(&actor, 9007, tags);
    let Err(refusal) = ingest_event(&state, &tenant, oversized, http_auth(&actor)).await else {
        panic!("a DM must stay within the people limit");
    };
    assert!(
        matches!(
            refusal,
            crate::handlers::ingest::IngestError::Rejected(ref message)
                if message.starts_with("invalid: ") && message.contains("9")
        ),
        "{refusal:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn create_side_effects_do_not_provision_a_missing_channel() {
    let state = state().await;
    let tenant = community(&state, "missing-create").await;
    let (owner, member) = (Keys::generate(), Keys::generate());
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &member, "member").await;
    set_creation(&state, &tenant, &owner, "maintainers")
        .await
        .expect("restrict");
    let id = Uuid::new_v4();
    let event = sign(
        &member,
        9007,
        vec![
            strs(&["h", &id.to_string()]),
            strs(&["name", "missing-create"]),
            strs(&["unlisted", "true"]),
        ],
    );
    let failure = handle_side_effects(&tenant, 9007, &event, &state, None)
        .await
        .expect_err("side effects require the channel created by ingest");
    assert!(matches!(
        failure.downcast_ref::<buzz_db::DbError>(),
        Some(buzz_db::DbError::ChannelNotFound(_))
    ));
}

/// A create that would make a shared channel reads the maintainer grant at
/// commit, under the membership-list lock: while a revoke holds the list, as
/// every roster change does while it commits, the create waits, and once the
/// revoke commits the create is refused.
/// Mutation: read the authority without the list lock → the create finishes
/// while the revoke is held → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_racing_revoke_is_seen_by_the_create() {
    let state = state().await;
    let tenant = community(&state, "revoke-race").await;
    let (owner, maintainer) = (Keys::generate(), Keys::generate());
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &maintainer, "member").await;
    set_grant(&state, &tenant, &owner, &maintainer, "maintainer", true)
        .await
        .expect("appoint");
    set_creation(&state, &tenant, &owner, "maintainers")
        .await
        .expect("restrict");

    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("pool");
    let mut revoke = pool.begin().await.expect("begin revoke");
    sqlx::query("SELECT 1 FROM relay_members WHERE community_id = $1 AND pubkey = $2 FOR UPDATE")
        .bind(tenant.community().as_uuid())
        .bind(maintainer.public_key().to_hex())
        .execute(&mut *revoke)
        .await
        .expect("hold the roster row");
    sqlx::query(
        "UPDATE relay_members SET grants = array_remove(grants, 'maintainer') \
         WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(maintainer.public_key().to_hex())
    .execute(&mut *revoke)
    .await
    .expect("revoke");
    lock_membership_list(&mut revoke, &state, &tenant).await;

    let create = tokio::spawn({
        let (state, tenant, maintainer) = (state.clone(), tenant.clone(), maintainer.clone());
        async move { create(&state, &tenant, &maintainer, &[]).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !create.is_finished(),
        "the create waits for the held revoke"
    );
    revoke.commit().await.expect("commit revoke");

    assert!(is_refusal(&create.await.expect("create task")));
}

/// The policy is read under the lock kind:9037 holds, in the same
/// transaction as the grant. A maintainer stays entitled while the owner
/// opens creation to members and then revokes the grant, so a create racing
/// both changes succeeds; it never combines the old policy with the new
/// grants.
/// Mutation: drop the shared policy lock from `channel_creation_policy_on`
/// → the create reads `maintainers`, then waits on the roster row and sees no
/// grant → refused → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_create_never_mixes_the_old_policy_with_new_grants() {
    let state = state().await;
    let tenant = community(&state, "policy-race").await;
    let (owner, maintainer) = (Keys::generate(), Keys::generate());
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &maintainer, "member").await;
    set_grant(&state, &tenant, &owner, &maintainer, "maintainer", true)
        .await
        .expect("appoint");
    set_creation(&state, &tenant, &owner, "maintainers")
        .await
        .expect("restrict");

    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("pool");
    let mut change = pool.begin().await.expect("begin");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_creation:{}", tenant.community().as_uuid()))
        .execute(&mut *change)
        .await
        .expect("hold the policy lock");
    sqlx::query("UPDATE communities SET channel_creation = 'members' WHERE id = $1")
        .bind(tenant.community().as_uuid())
        .execute(&mut *change)
        .await
        .expect("open creation");
    sqlx::query(
        "UPDATE relay_members SET grants = array_remove(grants, 'maintainer') \
         WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(maintainer.public_key().to_hex())
    .execute(&mut *change)
    .await
    .expect("revoke");

    let create = tokio::spawn({
        let (state, tenant, maintainer) = (state.clone(), tenant.clone(), maintainer.clone());
        async move { create(&state, &tenant, &maintainer, &[]).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !create.is_finished(),
        "the create waits for the policy change"
    );
    change.commit().await.expect("commit");
    create
        .await
        .expect("create task")
        .expect("allowed under the new policy");
}

/// A resend of a committed create gets its receipt even after the creator
/// lost the right to create: authority is decided only for a create that
/// inserts.
/// Mutation: decide authority before the insert → the resend is refused →
/// RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_committed_create_resent_after_a_revoke_is_acknowledged() {
    let state = state().await;
    let tenant = community(&state, "resend").await;
    let (owner, maintainer) = (Keys::generate(), Keys::generate());
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &maintainer, "member").await;
    set_grant(&state, &tenant, &owner, &maintainer, "maintainer", true)
        .await
        .expect("appoint");
    set_creation(&state, &tenant, &owner, "maintainers")
        .await
        .expect("restrict");
    let channel_id = Uuid::new_v4();
    let event = sign(
        &maintainer,
        9007,
        vec![
            strs(&["h", &channel_id.to_string()]),
            strs(&["name", &format!("c-{}", channel_id.simple())]),
        ],
    );
    let first = ingest_event(&state, &tenant, event.clone(), http_auth(&maintainer))
        .await
        .expect("create");
    assert!(first.accepted, "{}", first.message);
    set_grant(&state, &tenant, &owner, &maintainer, "maintainer", false)
        .await
        .expect("revoke");
    let resent = ingest_event(&state, &tenant, event, http_auth(&maintainer))
        .await
        .expect("resend");
    assert!(resent.accepted, "{}", resent.message);
    assert!(is_refusal(&create(&state, &tenant, &maintainer, &[]).await));
}

/// kind:9037 decides the sender's role again inside its transaction: a
/// demotion that commits while the command is in flight refuses it, and the
/// policy keeps its prior value. A maintainer grant alone never suffices.
/// Mutation: drop the roster read from `set_channel_creation_policy` → the
/// demoted admin's change commits → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_demoted_admin_cannot_change_the_policy() {
    let state = state().await;
    let tenant = community(&state, "policy-demote").await;
    let (owner, admin, maintainer) = (Keys::generate(), Keys::generate(), Keys::generate());
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &admin, "admin").await;
    seed(&state, &tenant, &maintainer, "member").await;
    set_grant(&state, &tenant, &owner, &maintainer, "maintainer", true)
        .await
        .expect("appoint");
    assert!(set_creation(&state, &tenant, &maintainer, "maintainers")
        .await
        .is_err());

    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("pool");
    let mut demote = pool.begin().await.expect("begin");
    sqlx::query("UPDATE relay_members SET role = 'member' WHERE community_id = $1 AND pubkey = $2")
        .bind(tenant.community().as_uuid())
        .bind(admin.public_key().to_hex())
        .execute(&mut *demote)
        .await
        .expect("demote");

    let change = tokio::spawn({
        let (state, tenant, admin) = (state.clone(), tenant.clone(), admin.clone());
        async move { set_creation(&state, &tenant, &admin, "maintainers").await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!change.is_finished(), "the change waits for the demotion");
    demote.commit().await.expect("commit");
    assert!(change.await.expect("change task").is_err());
    assert_eq!(
        state
            .db
            .get_channel_creation_policy(buzz_db::Scope::Home(tenant.community()))
            .await
            .expect("policy"),
        buzz_core::community::ChannelCreationPolicy::Members
    );
}
