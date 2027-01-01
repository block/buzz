//! Test the room workflow audience at persistent event ingest.

use std::{sync::Arc, time::Duration};

use buzz_core::kind::{
    KIND_GIT_ISSUE, KIND_GIT_REPO_ANNOUNCEMENT, KIND_REACTION, KIND_STREAM_MESSAGE,
    KIND_WORKFLOW_DEF,
};
use buzz_core::TenantContext;
use buzz_db::{channel::MemberRole, Scope};
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use serde_json::json;
use uuid::Uuid;

use super::group_state_postgres_tests::{community, create_channel, req_event_ids};
use super::ingest::{ingest_event, HttpAuthMethod, IngestAuth};
use crate::{config::Config, state::AppState};

fn signed(keys: &Keys, kind: u32, content: &str, tags: &[&[&str]]) -> Event {
    EventBuilder::new(Kind::Custom(kind as u16), content)
        .tags(
            tags.iter()
                .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
        )
        .sign_with_keys(keys)
        .unwrap()
}

async fn publish(state: &Arc<AppState>, tenant: &TenantContext, author: &Keys, event: &Event) {
    let ack = ingest_event(
        state,
        tenant,
        event.clone(),
        IngestAuth::Http {
            pubkey: author.public_key(),
            scopes: vec![
                buzz_auth::Scope::MessagesWrite,
                buzz_auth::Scope::ReposWrite,
            ],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        },
    )
    .await
    .expect("ingest signed event");
    assert!(ack.accepted, "{}", ack.message);
}

/// Removing the workflow audience check admits both restricted reactions.
/// Treating a NULL stamp as ordinary admits the unresolved reaction.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn room_reaction_workflow_only_runs_for_ordinary_stamp() {
    let mut config = Config::for_test();
    config.require_relay_membership = false;
    config.redis_url =
        std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy(&crate::test_support::database_url())
        .expect("writer pool");
    let state = crate::state::tests::build_test_state(config, pool).await;
    let tenant = community(&state, "workflow-audience").await;
    let repo_owner = Keys::generate();
    let room_owner = Keys::generate();
    let private = &[&["visibility", "private"][..]];
    let repo = create_channel(&state, &tenant, &repo_owner, private).await;
    let room = create_channel(&state, &tenant, &room_owner, private).await;
    let room_scope = Scope::Channel(tenant.community(), room);
    state
        .db
        .put_member(
            room_scope.clone(),
            &repo_owner.public_key().to_bytes(),
            Some(MemberRole::Member),
            Some(&room_owner.public_key().to_bytes()),
        )
        .await
        .expect("reactor joins the room");
    assert_eq!(
        state
            .db
            .get_member_role(
                Scope::Channel(tenant.community(), repo),
                &room_owner.public_key().to_bytes(),
            )
            .await
            .unwrap(),
        None,
        "workflow owner belongs only to the room"
    );

    let room_id = room.to_string();
    let repo_id = repo.to_string();
    let definition = Uuid::new_v4();
    let workflow = signed(
        &room_owner,
        KIND_WORKFLOW_DEF,
        "name: Watch reactions
trigger:
  on: reaction_added
steps:
  - id: wait
    action: delay
    duration: 1s
",
        &[&["d", &definition.to_string()], &["h", &room_id]],
    );
    let announcement = signed(
        &repo_owner,
        KIND_GIT_REPO_ANNOUNCEMENT,
        "",
        &[&["d", "private-repo"], &["buzz-channel", &repo_id]],
    );
    let coordinate = format!("30617:{}:private-repo", repo_owner.public_key().to_hex());
    let issue = signed(
        &repo_owner,
        KIND_GIT_ISSUE,
        "Private issue",
        &[&["a", &coordinate]],
    );
    let message = signed(
        &room_owner,
        KIND_STREAM_MESSAGE,
        "Ordinary room message",
        &[&["h", &room_id]],
    );
    for (author, event) in [
        (&room_owner, &workflow),
        (&repo_owner, &announcement),
        (&repo_owner, &issue),
        (&room_owner, &message),
    ] {
        publish(&state, &tenant, author, event).await;
    }
    assert!(
        req_event_ids(
            &state,
            &tenant,
            &room_owner,
            json!({"ids": [issue.id.to_hex()]}),
        )
        .await
        .is_empty(),
        "only repo members can read the issue"
    );

    let message_id = message.id.to_hex();
    let ordinary = signed(&repo_owner, KIND_REACTION, "+", &[&["e", &message_id]]);
    let restricted = signed(
        &repo_owner,
        KIND_REACTION,
        "👀",
        &[&["e", &issue.id.to_hex()], &["e", &message_id]],
    );
    let unresolved = signed(
        &repo_owner,
        KIND_REACTION,
        "👍",
        &[&["e", &"00".repeat(32)], &["e", &message_id]],
    );
    for (reaction, expected_stamp) in [
        (&ordinary, Some("")),
        (&restricted, Some(coordinate.as_str())),
        (&unresolved, None),
    ] {
        publish(&state, &tenant, &repo_owner, reaction).await;
        let (channel, stamp): (Option<Uuid>, Option<String>) = sqlx::query_as(
            "SELECT channel_id, repo_coordinate FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(tenant.community().as_uuid())
        .bind(reaction.id.as_bytes().as_slice())
        .fetch_one(state.db.pool())
        .await
        .expect("read stored reaction");
        assert_eq!(channel, Some(room));
        assert_eq!(stamp.as_deref(), expected_stamp);
    }

    // Ingest returns before its detached post-commit task runs. Give both
    // restricted reactions a bounded observation window even if the ordinary
    // run appears first.
    let ordinary_id = ordinary.id.as_bytes().as_slice();
    let mut saw_ordinary = false;
    let mut poll = tokio::time::interval(Duration::from_millis(100));
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            poll.tick().await;
            let runs = state
                .db
                .list_workflow_runs(room_scope.clone(), definition, 4)
                .await
                .expect("list room workflow runs");
            for run in runs {
                assert_eq!(
                    run.trigger_event_id.as_deref(),
                    Some(ordinary_id),
                    "a reaction with a restricted or unresolved audience created a run"
                );
                saw_ordinary = true;
            }
        }
    })
    .await;
    assert!(result.is_err(), "observe the full dispatch window");
    assert!(
        saw_ordinary,
        "an ordinary reaction must still trigger the workflow"
    );
}
