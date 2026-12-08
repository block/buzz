//! Postgres-backed tests for the `admin_adds` channel setting over the real
//! ingest path: kind:9007 and kind:9002 set it, kind:39000 publishes it, and
//! while it is on only owners and admins admit anyone.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{
    community, create_channel, edit_channel, group_state_tags, http_auth, state,
};
use crate::handlers::ingest::ingest_event;
use crate::handlers::side_effects::{join_channel_as_self, SelfJoinOutcome};
use crate::state::AppState;

/// Ingest a kind of `keys` in `channel_id` with `extra` tags after the `h`,
/// and return the refusal message, if any.
async fn send(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    kind: u16,
    channel_id: Uuid,
    extra: &[&[&str]],
) -> Result<(), String> {
    let mut tags = vec![Tag::parse(["h", &channel_id.to_string()]).unwrap()];
    for tag in extra {
        tags.push(Tag::parse(tag.iter().copied()).unwrap());
    }
    let event = EventBuilder::new(Kind::Custom(kind), "hi")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign");
    match ingest_event(state, tenant, event, http_auth(keys)).await {
        Ok(result) if result.accepted => Ok(()),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

fn has_marker(tags: &[Vec<String>], name: &str) -> bool {
    tags.iter().any(|tag| tag.len() == 1 && tag[0] == name)
}

async fn role(
    state: &AppState,
    tenant: &TenantContext,
    channel_id: Uuid,
    keys: &Keys,
) -> Option<String> {
    state
        .db
        .get_member_role(
            buzz_db::Scope::Channel(tenant.community(), channel_id),
            &keys.public_key().to_bytes(),
        )
        .await
        .expect("read role")
}

/// A channel created with `admin_adds` publishes it with NIP-29 `closed`.
/// Nobody joins or posts in it on their own, a member adds nobody and cannot
/// change the setting, and a relay admin cannot make it a default channel. Turned
/// off by its owner, the usual open-channel rules return.
/// Mutation: drop `restricted` for `admin_adds`, the kind:9021 refusal or its
/// active-member skip, the `decide_member_put` rule or its non-member no-op
/// guard, the non-member post rule, `admin_adds` from the privileged kind:9002
/// tags, or the `auto_join` refusal → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_owners_and_admins_admit_in_an_admin_adds_channel() {
    let state = state().await;
    let tenant = community(&state, "admin-adds").await;
    let (owner, admin, member, outsider) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let channel_id = create_channel(&state, &tenant, &owner, &[&["admin_adds", "true"]]).await;
    let tags = group_state_tags(&state, &tenant, channel_id, 39000).await;
    assert!(has_marker(&tags, "admin_adds"), "{tags:?}");
    assert!(has_marker(&tags, "closed"), "{tags:?}");
    assert!(has_marker(&tags, "restricted"), "{tags:?}");
    assert!(has_marker(&tags, "public"), "{tags:?}");

    for (who, role) in [(&admin, "admin"), (&member, "member")] {
        let p = who.public_key().to_hex();
        send(
            &state,
            &tenant,
            &owner,
            9000,
            channel_id,
            &[&["p", &p], &["role", role]],
        )
        .await
        .expect("owner adds");
    }

    let refused = send(&state, &tenant, &outsider, 9021, channel_id, &[])
        .await
        .expect_err("self-join");
    assert!(
        refused.contains("restricted: only owners and admins"),
        "{refused}"
    );
    // An active member's join changes nothing, so it still succeeds, and the
    // join side effect skips them rather than refusing.
    send(&state, &tenant, &member, 9021, channel_id, &[])
        .await
        .expect("an active member's join");
    assert_eq!(
        join_channel_as_self(&tenant, &state, channel_id, &member.public_key().to_bytes())
            .await
            .expect("an active member's self-join"),
        SelfJoinOutcome::AlreadyMember
    );
    assert!(
        join_channel_as_self(
            &tenant,
            &state,
            channel_id,
            &outsider.public_key().to_bytes()
        )
        .await
        .is_err(),
        "a non-member's self-join is refused"
    );
    assert_eq!(
        role(&state, &tenant, channel_id, &member).await.as_deref(),
        Some("member")
    );
    assert!(
        send(&state, &tenant, &outsider, 9, channel_id, &[])
            .await
            .is_err(),
        "a non-member must not post where they could not join"
    );
    let outsider_hex = outsider.public_key().to_hex();
    // Naming an existing member changes nothing, but a non-member still
    // writes nothing here.
    let member_hex = member.public_key().to_hex();
    let refused = send(
        &state,
        &tenant,
        &outsider,
        9000,
        channel_id,
        &[&["p", &member_hex]],
    )
    .await
    .expect_err("non-member no-op add");
    assert!(refused.contains("only owners and admins"), "{refused}");
    let refused = send(
        &state,
        &tenant,
        &member,
        9000,
        channel_id,
        &[&["p", &outsider_hex]],
    )
    .await
    .expect_err("member adds");
    assert!(refused.contains("only owners and admins"), "{refused}");
    assert_eq!(role(&state, &tenant, channel_id, &outsider).await, None);

    assert!(
        edit_channel(
            &state,
            &tenant,
            &member,
            channel_id,
            &[&["admin_adds", "false"]]
        )
        .await
        .is_err(),
        "a member must not turn admin_adds off"
    );
    // `auto_join` is a relay admin's setting; even they can't set it here.
    let relay_admin = Keys::generate();
    state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(tenant.community()),
            &relay_admin.public_key().to_hex(),
            "admin",
            None,
            &Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("seed relay admin");
    let refused = edit_channel(
        &state,
        &tenant,
        &relay_admin,
        channel_id,
        &[&["auto_join", "true"]],
    )
    .await
    .expect_err("auto_join while admin_adds is on");
    assert!(refused.contains("auto_join is not available"), "{refused}");

    send(
        &state,
        &tenant,
        &admin,
        9000,
        channel_id,
        &[&["p", &outsider_hex]],
    )
    .await
    .expect("an admin adds");
    assert_eq!(
        role(&state, &tenant, channel_id, &outsider)
            .await
            .as_deref(),
        Some("member")
    );

    edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["admin_adds", "false"]],
    )
    .await
    .expect("owner turns admin_adds off");
    let tags = group_state_tags(&state, &tenant, channel_id, 39000).await;
    assert!(!has_marker(&tags, "admin_adds"), "{tags:?}");
    assert!(!has_marker(&tags, "closed"), "{tags:?}");
    assert!(!has_marker(&tags, "restricted"), "{tags:?}");
    let later = Keys::generate();
    send(&state, &tenant, &later, 9021, channel_id, &[])
        .await
        .expect("self-join once admin_adds is off");
}

/// An owner turns `admin_adds` on for an existing channel with kind:9002,
/// and an admin may too. Without the tag a create leaves it off.
/// Mutation: leave `admin_adds` out of `persist_edit_metadata`, or default it
/// on at create → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn owners_and_admins_turn_admin_adds_on_with_an_edit() {
    let state = state().await;
    let tenant = community(&state, "admin-adds-edit").await;
    let (owner, admin) = (Keys::generate(), Keys::generate());
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let tags = group_state_tags(&state, &tenant, channel_id, 39000).await;
    assert!(!has_marker(&tags, "admin_adds"), "default off: {tags:?}");

    let admin_hex = admin.public_key().to_hex();
    send(
        &state,
        &tenant,
        &owner,
        9000,
        channel_id,
        &[&["p", &admin_hex], &["role", "admin"]],
    )
    .await
    .expect("owner adds admin");
    edit_channel(
        &state,
        &tenant,
        &admin,
        channel_id,
        &[&["admin_adds", "true"]],
    )
    .await
    .expect("an admin turns admin_adds on");
    let channel = state
        .db
        .get_channel(buzz_db::Scope::Channel(tenant.community(), channel_id))
        .await
        .expect("channel");
    assert!(channel.admin_adds);
    let tags = group_state_tags(&state, &tenant, channel_id, 39000).await;
    assert!(has_marker(&tags, "admin_adds"), "{tags:?}");
    let refused = send(&state, &tenant, &Keys::generate(), 9021, channel_id, &[])
        .await
        .expect_err("self-join");
    assert!(
        refused.contains("restricted: only owners and admins"),
        "{refused}"
    );
}

/// Released apps join every invitee to the starter channels, open unarchived
/// streams named `general` and `welcome-everyone`, by kind:9021 and retry a
/// refusal forever. So `admin_adds` is refused on one, at create and by any
/// edit that would leave one with it on, and allowed once it is not a starter.
/// It is refused the same way on any channel type but stream, forum and
/// group, where an edit may not carry the tag at all, `false` included.
/// Mutation: drop the starter or type check from `admin_adds_refusal`, drop
/// the edit's any-tag type check, drop its call from `insert_channel_rows` or
/// from `apply_channel_metadata_event`, or decide it on the stored state
/// instead of the state the edit leaves → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn admin_adds_is_refused_on_starters_and_non_stream_channels() {
    let state = state().await;
    let tenant = community(&state, "admin-adds-starter").await;
    let owner = Keys::generate();
    let starter_refusal = |result: Result<(), String>, what: &str| {
        let refused = result.expect_err(what);
        assert!(
            refused.contains("not available on the general and welcome-everyone"),
            "{what}: {refused}"
        );
    };

    for name in ["general", " Welcome-Everyone "] {
        starter_refusal(
            send(
                &state,
                &tenant,
                &owner,
                9007,
                Uuid::new_v4(),
                &[&["name", name], &["admin_adds", "true"]],
            )
            .await,
            "create a starter with admin_adds",
        );
    }

    let general = Uuid::new_v4();
    send(
        &state,
        &tenant,
        &owner,
        9007,
        general,
        &[&["name", "general"]],
    )
    .await
    .expect("create general");
    starter_refusal(
        edit_channel(&state, &tenant, &owner, general, &[&["admin_adds", "true"]]).await,
        "turn admin_adds on in general",
    );

    // Not a starter while private or archived, so it may be turned on then,
    // but opening or unarchiving it again is refused.
    edit_channel(
        &state,
        &tenant,
        &owner,
        general,
        &[&["archived", "true"], &["admin_adds", "true"]],
    )
    .await
    .expect("archive general with admin_adds");
    starter_refusal(
        edit_channel(&state, &tenant, &owner, general, &[&["archived", "false"]]).await,
        "unarchive general with admin_adds on",
    );

    // A channel with admin_adds on cannot be renamed into a starter.
    let leads = create_channel(&state, &tenant, &owner, &[&["admin_adds", "true"]]).await;
    starter_refusal(
        edit_channel(
            &state,
            &tenant,
            &owner,
            leads,
            &[&["name", "welcome-everyone"]],
        )
        .await,
        "rename into a starter",
    );

    // Any other name, or a private channel named general, is fine.
    let private = Uuid::new_v4();
    send(
        &state,
        &tenant,
        &owner,
        9007,
        private,
        &[
            &["name", "general"],
            &["visibility", "private"],
            &["admin_adds", "true"],
        ],
    )
    .await
    .expect("a private channel named general may use admin_adds");

    // Only streams, forums and groups take it: a DM grows by kind:41011,
    // which never reads admin_adds.
    let type_refusal = |result: Result<(), String>, what: &str| {
        let refused = result.expect_err(what);
        assert!(
            refused.contains("only available on stream, forum and group"),
            "{what}: {refused}"
        );
    };
    let member = Keys::generate().public_key().to_hex();
    type_refusal(
        send(
            &state,
            &tenant,
            &owner,
            9007,
            Uuid::new_v4(),
            &[
                &["name", "a-dm"],
                &["channel_type", "dm"],
                &["p", &member],
                &["admin_adds", "true"],
            ],
        )
        .await,
        "create a DM with admin_adds",
    );
    let dm = Uuid::new_v4();
    send(
        &state,
        &tenant,
        &owner,
        9007,
        dm,
        &[&["name", "a-dm"], &["channel_type", "dm"], &["p", &member]],
    )
    .await
    .expect("create a DM");
    type_refusal(
        edit_channel(&state, &tenant, &owner, dm, &[&["admin_adds", "true"]]).await,
        "turn admin_adds on in a DM",
    );
    // `false` too: a type that can never have it takes no `admin_adds` tag.
    type_refusal(
        edit_channel(&state, &tenant, &owner, dm, &[&["admin_adds", "false"]]).await,
        "write admin_adds false in a DM",
    );
    let forum = Uuid::new_v4();
    send(
        &state,
        &tenant,
        &owner,
        9007,
        forum,
        &[
            &["name", "ideas"],
            &["channel_type", "forum"],
            &["admin_adds", "true"],
        ],
    )
    .await
    .expect("a forum may use admin_adds");
}

/// A non-member may write (post, join a huddle) only where joining would give
/// a role that can write, so never while `admin_adds` is on. The huddle
/// pre-join and under-lock rechecks share this rule.
/// Mutation: drop `!admin_adds` from `non_member_may_post` → RED.
#[test]
fn non_members_never_write_where_they_could_not_join() {
    use crate::handlers::ingest::non_member_may_post;
    for (visibility, join_role, admin_adds, expected) in [
        ("open", "member", false, true),
        ("open", "member", true, false),
        ("open", "guest", false, false),
        ("open", "guest", true, false),
        ("private", "member", false, false),
        ("private", "member", true, false),
    ] {
        assert_eq!(
            non_member_may_post(visibility, join_role, admin_adds),
            expected,
            "{visibility} {join_role} admin_adds={admin_adds}"
        );
    }
}
