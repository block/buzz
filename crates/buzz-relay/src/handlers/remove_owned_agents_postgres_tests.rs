//! Removing a person from a private channel also removes their agents there.

use buzz_core::{kind::KIND_NIP29_REMOVE_USER, TenantContext};
use buzz_db::{channel::MemberRole, Scope};
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::{
    group_state_postgres_tests::{community, create_channel, http_auth, state},
    ingest::{ingest_event, IngestError},
};
use crate::state::AppState;

async fn record_owner(state: &AppState, tenant: &TenantContext, agent: &Keys, owner: &Keys) {
    let agent = agent.public_key().to_bytes();
    let owner = owner.public_key().to_bytes();
    for key in [&agent, &owner] {
        state
            .db
            .ensure_user(Scope::Home(tenant.community()), key)
            .await
            .expect("user");
    }
    assert!(state
        .db
        .set_agent_owner(Scope::Home(tenant.community()), &agent, &owner)
        .await
        .expect("owner link"));
}

async fn add(state: &AppState, tenant: &TenantContext, channel: Uuid, member: &Keys, actor: &Keys) {
    state
        .db
        .add_member(
            Scope::Channel(tenant.community(), channel),
            &member.public_key().to_bytes(),
            MemberRole::Member,
            Some(&actor.public_key().to_bytes()),
        )
        .await
        .expect("add member");
}

async fn active(state: &AppState, tenant: &TenantContext, channel: Uuid, member: &Keys) -> bool {
    state
        .db
        .get_member_role(
            Scope::Channel(tenant.community(), channel),
            &member.public_key().to_bytes(),
        )
        .await
        .expect("member role")
        .is_some()
}

async fn remove(
    state: &std::sync::Arc<AppState>,
    tenant: &TenantContext,
    channel: Uuid,
    actor: &Keys,
    target: &Keys,
) {
    let event = EventBuilder::new(Kind::Custom(KIND_NIP29_REMOVE_USER as u16), "")
        .allow_self_tagging()
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["p", &target.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(actor)
        .expect("sign removal");
    let result = ingest_event(state, tenant, event, http_auth(actor))
        .await
        .expect("ingest removal");
    assert!(result.accepted, "{}", result.message);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn private_channel_removal_is_scoped_to_the_persons_agents_and_channel() {
    let state = state().await;
    let tenant = community(&state, "remove-owned-agents").await;
    let [admin, person, agent1, agent2, other_owner, other_agent, other_person] =
        std::array::from_fn(|_| Keys::generate());
    record_owner(&state, &tenant, &agent1, &person).await;
    record_owner(&state, &tenant, &agent2, &person).await;
    record_owner(&state, &tenant, &other_agent, &other_owner).await;

    let channel = create_channel(&state, &tenant, &admin, &[&["visibility", "private"]]).await;
    let other_channel =
        create_channel(&state, &tenant, &admin, &[&["visibility", "private"]]).await;
    for member in [&person, &agent1, &agent2, &other_agent, &other_person] {
        add(&state, &tenant, channel, member, &admin).await;
        assert!(active(&state, &tenant, channel, member).await);
    }
    for member in [&person, &agent1, &agent2] {
        add(&state, &tenant, other_channel, member, &admin).await;
        assert!(active(&state, &tenant, other_channel, member).await);
    }

    let agent_key = agent1.public_key().to_bytes();
    let cached = || state.is_member_cached(tenant.community(), channel, &agent_key);
    assert!(cached().await.unwrap());
    remove(&state, &tenant, channel, &admin, &person).await;
    assert!(!cached().await.unwrap());
    for member in [&person, &agent1, &agent2] {
        assert!(
            !active(&state, &tenant, channel, member).await,
            "removed person and their agents must leave the private channel"
        );
        assert!(
            active(&state, &tenant, other_channel, member).await,
            "another channel must be unchanged"
        );
    }
    for member in [&admin, &other_agent, &other_person] {
        assert!(
            active(&state, &tenant, channel, member).await,
            "unrelated members must remain"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn leaving_a_private_channel_removes_the_persons_agent() {
    let state = state().await;
    let tenant = community(&state, "leave-owned-agent").await;
    let [admin, person, agent] = std::array::from_fn(|_| Keys::generate());
    record_owner(&state, &tenant, &agent, &person).await;
    let channel = create_channel(&state, &tenant, &admin, &[&["visibility", "private"]]).await;
    for member in [&person, &agent] {
        add(&state, &tenant, channel, member, &admin).await;
        assert!(active(&state, &tenant, channel, member).await);
    }
    let leave = EventBuilder::new(Kind::Custom(9022), "")
        .tags([Tag::parse(["h", &channel.to_string()]).unwrap()])
        .sign_with_keys(&person)
        .unwrap();
    let result = ingest_event(&state, &tenant, leave, http_auth(&person))
        .await
        .expect("leave");
    assert!(result.accepted, "{}", result.message);
    assert!(!active(&state, &tenant, channel, &person).await);
    assert!(!active(&state, &tenant, channel, &agent).await);
    assert!(active(&state, &tenant, channel, &admin).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn removing_a_person_from_an_open_channel_keeps_their_agent() {
    let state = state().await;
    let tenant = community(&state, "open-remove-agent-control").await;
    let [admin, person, agent] = std::array::from_fn(|_| Keys::generate());
    record_owner(&state, &tenant, &agent, &person).await;
    let channel = create_channel(&state, &tenant, &admin, &[&["visibility", "open"]]).await;
    for member in [&person, &agent] {
        add(&state, &tenant, channel, member, &admin).await;
        assert!(active(&state, &tenant, channel, member).await);
    }
    remove(&state, &tenant, channel, &admin, &person).await;
    assert!(!active(&state, &tenant, channel, &person).await);
    assert!(active(&state, &tenant, channel, &agent).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_can_leave_with_an_owner_agent_when_another_owner_remains() {
    let state = state().await;
    let tenant = community(&state, "leave-owner-agent").await;
    let [owner, person, agent] = std::array::from_fn(|_| Keys::generate());
    record_owner(&state, &tenant, &agent, &person).await;
    for kind in [9001, 9022] {
        let channel = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
        add(&state, &tenant, channel, &person, &owner).await;
        state
            .db
            .put_member(
                Scope::Channel(tenant.community(), channel),
                &agent.public_key().to_bytes(),
                Some(MemberRole::Owner),
                Some(&owner.public_key().to_bytes()),
            )
            .await
            .expect("add agent as second owner");

        if kind == 9001 {
            remove(&state, &tenant, channel, &person, &person).await;
        } else {
            let leave = EventBuilder::new(Kind::Custom(9022), "")
                .tags([Tag::parse(["h", &channel.to_string()]).unwrap()])
                .sign_with_keys(&person)
                .unwrap();
            let result = ingest_event(&state, &tenant, leave, http_auth(&person))
                .await
                .expect("leave");
            assert!(result.accepted, "{}", result.message);
        }
        assert!(!active(&state, &tenant, channel, &person).await);
        assert!(!active(&state, &tenant, channel, &agent).await);
        assert!(active(&state, &tenant, channel, &owner).await);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn leaving_is_refused_atomically_if_person_and_agent_are_the_only_owners() {
    let state = state().await;
    let tenant = community(&state, "remove-agent-last-owner").await;
    let [person, agent] = std::array::from_fn(|_| Keys::generate());
    record_owner(&state, &tenant, &agent, &person).await;
    let channel = create_channel(&state, &tenant, &person, &[&["visibility", "private"]]).await;
    state
        .db
        .put_member(
            Scope::Channel(tenant.community(), channel),
            &agent.public_key().to_bytes(),
            Some(MemberRole::Owner),
            Some(&person.public_key().to_bytes()),
        )
        .await
        .expect("add agent as second owner");
    for member in [&person, &agent] {
        assert_eq!(
            state
                .db
                .get_member_role(
                    Scope::Channel(tenant.community(), channel),
                    &member.public_key().to_bytes(),
                )
                .await
                .expect("owner role")
                .as_deref(),
            Some("owner")
        );
    }
    for kind in [9001, 9022] {
        let mut builder = EventBuilder::new(Kind::Custom(kind), "")
            .allow_self_tagging()
            .tags([Tag::parse(["h", &channel.to_string()]).unwrap()]);
        if kind == 9001 {
            builder = builder.tags([Tag::parse(["p", &person.public_key().to_hex()]).unwrap()]);
        }
        let event = builder.sign_with_keys(&person).expect("sign leave");
        let event_id = event.id;
        let refusal = ingest_event(&state, &tenant, event, http_auth(&person)).await;
        assert!(
            matches!(refusal, Err(IngestError::Rejected(ref message)) if message.contains("last owner")),
            "expected a last-owner refusal, got {:?}",
            refusal.as_ref().map(|result| &result.message)
        );
        assert!(
            state
                .db
                .get_event_by_id(Scope::Community(tenant.community()), event_id.as_bytes())
                .await
                .expect("query refused event")
                .is_none(),
            "refused removal must not be stored"
        );
    }
    for member in [&person, &agent] {
        assert_eq!(
            state
                .db
                .get_member_role(
                    Scope::Channel(tenant.community(), channel),
                    &member.public_key().to_bytes(),
                )
                .await
                .expect("owner role after refusal")
                .as_deref(),
            Some("owner")
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn moderator_kick_removes_personal_agents_and_recovery_skips_readded_agents() {
    let state = state().await;
    let tenant = community(&state, "kick-owned-agent").await;
    let [admin, person, agent] = std::array::from_fn(|_| Keys::generate());
    record_owner(&state, &tenant, &agent, &person).await;
    let channel = create_channel(&state, &tenant, &admin, &[&["visibility", "private"]]).await;
    for member in [&person, &agent] {
        add(&state, &tenant, channel, member, &admin).await;
    }
    let scope = Scope::Channel(tenant.community(), channel);
    let target = person.public_key().to_bytes();
    state
        .db
        .deploy_kick_member(scope.clone(), &target, admin.public_key().as_bytes())
        .await
        .unwrap();
    assert!(!active(&state, &tenant, channel, &agent).await);
    assert_eq!(
        state
            .db
            .agents_removed_with_member(scope.clone(), &target)
            .await
            .unwrap(),
        vec![agent.public_key().to_bytes().to_vec()]
    );
    super::side_effects::apply_kick_live_side_effects(&tenant, &state, channel, &target)
        .await
        .unwrap();
    add(&state, &tenant, channel, &agent, &admin).await;
    assert!(state
        .db
        .agents_removed_with_member(scope, &target)
        .await
        .unwrap()
        .is_empty());
}
