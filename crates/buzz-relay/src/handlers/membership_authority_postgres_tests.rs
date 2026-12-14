//! Postgres-backed tests for channels that name a membership authority
//! (NIP-MA) through the real ingest path: creating one, what the relay then
//! publishes about it, and every route that would otherwise change its
//! membership. Nothing but the authority's own list (a later change) may.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, group_state_tags, http_auth, state};
use super::membership_authority::CREATE_WITH_MEMBERS;
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

/// `base` with `BUZZ_MEMBERSHIP_AUTHORITY_ENABLED` set as `enabled`.
pub(super) fn with_flag(base: &Arc<AppState>, enabled: bool) -> Arc<AppState> {
    let mut state = (**base).clone();
    let mut config = (*state.config).clone();
    config.membership_authority_enabled = enabled;
    state.config = Arc::new(config);
    Arc::new(state)
}

/// Ingest an event that `keys` signs; `Err` carries the refusal.
async fn try_publish(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    kind: u16,
    tags: &[&[&str]],
) -> Result<(), String> {
    let tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).expect("tag"))
        .collect();
    let event = EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign");
    match ingest_event(state, tenant, event, http_auth(keys)).await {
        Ok(result) if result.accepted => Ok(()),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// Try a kind:9007 with `extra` tags after the id and name; returns the new
/// channel's id with the outcome.
async fn try_create(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    extra: &[&[&str]],
) -> (Uuid, Result<(), String>) {
    let id = Uuid::new_v4();
    let h = id.to_string();
    let name = format!("sealed-{}", id.simple());
    let (h_tag, name_tag) = (["h", h.as_str()], ["name", name.as_str()]);
    let mut tags: Vec<&[&str]> = vec![&h_tag, &name_tag];
    tags.extend_from_slice(extra);
    (id, try_publish(state, tenant, keys, 9007, &tags).await)
}

async fn count_events(state: &AppState, tenant: &TenantContext, channel: Uuid, kind: i32) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id = $2 AND kind = $3",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(kind)
    .fetch_one(state.db.pool())
    .await
    .expect("count events")
}

/// The global membership notices (kind:44100, stored without a channel)
/// that name `channel` in their `h` tag.
async fn added_notices(state: &AppState, tenant: &TenantContext, channel: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE community_id = $1 AND kind = 44100 \
         AND tags @> $2::jsonb",
    )
    .bind(tenant.community().as_uuid())
    .bind(serde_json::json!([["h", channel.to_string()]]))
    .fetch_one(state.db.pool())
    .await
    .expect("count notices")
}

async fn member_rows(state: &AppState, tenant: &TenantContext, channel: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM channel_members WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_one(state.db.pool())
    .await
    .expect("count members")
}

fn values<'a>(tags: &'a [Vec<String>], name: &str) -> Vec<&'a str> {
    tags.iter()
        .filter(|tag| tag[0] == name)
        .map(|tag| tag.get(1).map(String::as_str).unwrap_or_default())
        .collect()
}

/// With the flag on, a kind:9007 naming an authority stores the key and
/// creates a channel with no members: no owner row, no relay kind:39002, no
/// kind:44100 for the creator, and a kind:39001 that names no admin. The
/// relay's kind:39000 names the authority and the community once each. The
/// same create without the tag is an ordinary channel: it has its owner, a
/// roster and a notice, and its kind:39000 names the community but no
/// authority. All three
/// channel types the NIP allows work.
/// Mutation: drop the `membership_authority` plumbing from the create, the
/// `community` tag from `group_metadata_tags` (or make it depend on the
/// authority), the owner skip in `insert_channel_rows`, the 39002 guard in
/// `store_group_members_event`, or the notice skip in `handle_create_group`
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_flagged_create_makes_a_sealed_channel_with_no_members() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-create").await;
    let creator = Keys::generate();
    let authority = Keys::generate().public_key().to_hex();

    for channel_type in ["stream", "forum", "group"] {
        let (channel, created) = try_create(
            &state,
            &tenant,
            &creator,
            &[
                &["channel_type", channel_type],
                &["membership_authority", &authority],
            ],
        )
        .await;
        created.unwrap_or_else(|error| panic!("{channel_type}: {error}"));
        assert_eq!(
            member_rows(&state, &tenant, channel).await,
            0,
            "{channel_type}"
        );
        assert_eq!(count_events(&state, &tenant, channel, 39002).await, 0);
        assert_eq!(added_notices(&state, &tenant, channel).await, 0);
        assert_eq!(count_events(&state, &tenant, channel, 39001).await, 1);

        let metadata = group_state_tags(&state, &tenant, channel, 39000).await;
        assert_eq!(
            values(&metadata, "membership_authority"),
            vec![authority.as_str()]
        );
        assert_eq!(
            values(&metadata, "community"),
            vec![tenant.community().as_uuid().to_string()]
        );
        let admins = group_state_tags(&state, &tenant, channel, 39001).await;
        assert!(values(&admins, "p").is_empty(), "{admins:?}");
    }

    let (ordinary, created) = try_create(&state, &tenant, &creator, &[]).await;
    created.expect("an ordinary create");
    assert_eq!(member_rows(&state, &tenant, ordinary).await, 1);
    assert_eq!(count_events(&state, &tenant, ordinary, 39002).await, 1);
    assert_eq!(added_notices(&state, &tenant, ordinary).await, 1);
    let metadata = group_state_tags(&state, &tenant, ordinary, 39000).await;
    assert!(values(&metadata, "membership_authority").is_empty());
    // The community is on every channel's metadata (an owner copies it into
    // an upgrade list), as one NIP-GG `community` tag.
    assert_eq!(
        values(&metadata, "community"),
        vec![tenant.community().as_uuid().to_string()]
    );
}

/// An agent's kind:9007 naming an authority makes no co-owner of the agent's
/// owner: no member row, no kind:44100 and no kind:39002, and the owner's
/// placement policy is not asked, so an owner who refuses every add doesn't
/// refuse the create.
/// Mutation: drop the `!sealed` condition on the co-owner in
/// `create_channel_with_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agents_sealed_create_adds_no_co_owner() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-agent-create").await;
    let scope = buzz_db::Scope::Home(tenant.community());
    for policy in ["anyone", "nobody"] {
        let (agent, owner) = (Keys::generate(), Keys::generate());
        for keys in [&agent, &owner] {
            state
                .db
                .ensure_user(scope.clone(), &keys.public_key().to_bytes())
                .await
                .expect("ensure user");
        }
        assert!(state
            .db
            .set_agent_owner(
                scope.clone(),
                &agent.public_key().to_bytes(),
                &owner.public_key().to_bytes(),
            )
            .await
            .expect("record owner"));
        state
            .db
            .set_channel_add_policy(scope.clone(), &owner.public_key().to_bytes(), policy)
            .await
            .expect("set policy");
        let authority = Keys::generate().public_key().to_hex();
        let (channel, created) = try_create(
            &state,
            &tenant,
            &agent,
            &[&["membership_authority", &authority]],
        )
        .await;
        created.unwrap_or_else(|error| panic!("{policy}: {error}"));
        assert_eq!(member_rows(&state, &tenant, channel).await, 0, "{policy}");
        assert_eq!(added_notices(&state, &tenant, channel).await, 0, "{policy}");
        assert_eq!(count_events(&state, &tenant, channel, 39002).await, 0);
    }
}

/// The relay does not advertise the extension in this change, flag on or
/// off: it can create authority channels but accepts no authority list yet,
/// so it does not support the NIP.
/// Mutation: advertise `buzz-membership-authority` from `nip11_document` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip11_does_not_advertise_the_extension_yet() {
    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-nip11").await;
    let document = serde_json::to_value(
        crate::nip11::nip11_document(&on, tenant.host())
            .await
            .expect("NIP-11 document"),
    )
    .expect("serialize NIP-11");
    let extensions = document["supported_extensions"]
        .as_array()
        .expect("supported_extensions");
    assert!(
        !extensions.contains(&serde_json::json!(
            buzz_core::membership_authority::NIP11_EXTENSION
        )),
        "{extensions:?}"
    );
}

/// With the flag off the tag is ignored, whatever it holds: the channel is
/// an ordinary one with its owner and no authority. With it on, a bad value,
/// a second tag, a type the NIP does not allow, or any `p` tag is refused and
/// writes no channel.
/// Mutation: stop reading the flag in `create_authority`, or drop one of its
/// checks → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_flag_and_the_tag_decide_whether_a_create_is_sealed() {
    let on = with_flag(&state().await, true);
    let off = with_flag(&on, false);
    let tenant = community(&on, "authority-flag").await;
    let creator = Keys::generate();
    let authority = Keys::generate().public_key().to_hex();

    for tag_value in [authority.as_str(), "not a key"] {
        let (channel, created) = try_create(
            &off,
            &tenant,
            &creator,
            &[&["membership_authority", tag_value]],
        )
        .await;
        created.expect("flag off ignores the tag");
        assert_eq!(member_rows(&off, &tenant, channel).await, 1);
        let record = off
            .db
            .get_channel(buzz_db::Scope::Channel(tenant.community(), channel))
            .await
            .expect("channel");
        assert_eq!(record.membership_authority, None);
        let metadata = group_state_tags(&off, &tenant, channel, 39000).await;
        assert!(values(&metadata, "membership_authority").is_empty());
    }

    let upper = authority.to_uppercase();
    let person = Keys::generate().public_key().to_hex();
    for (case, extra, reason) in [
        (
            "short key",
            vec![vec!["membership_authority", &authority[..60]]],
            "lowercase hex public key",
        ),
        (
            "uppercase key",
            vec![vec!["membership_authority", &upper]],
            "lowercase hex public key",
        ),
        (
            "bare tag",
            vec![vec!["membership_authority"]],
            "lowercase hex public key",
        ),
        (
            "two tags",
            vec![
                vec!["membership_authority", &authority],
                vec!["membership_authority", &authority],
            ],
            "only one membership_authority tag",
        ),
        (
            "a DM type",
            vec![
                vec!["channel_type", "dm"],
                vec!["membership_authority", &authority],
            ],
            "stream, forum or group",
        ),
        (
            "a system type",
            vec![
                vec!["channel_type", "system"],
                vec!["membership_authority", &authority],
            ],
            "stream, forum or group",
        ),
        (
            "a member",
            vec![vec!["membership_authority", &authority], vec!["p", &person]],
            CREATE_WITH_MEMBERS,
        ),
    ] {
        let extra: Vec<&[&str]> = extra.iter().map(Vec::as_slice).collect();
        let (channel, created) = try_create(&on, &tenant, &creator, &extra).await;
        match created {
            Err(message) => assert!(
                message.contains("invalid:") && message.contains(reason),
                "{case}: {message:?} lacks {reason:?}"
            ),
            Ok(()) => panic!("{case}: accepted"),
        }
        assert!(
            matches!(
                on.db
                    .get_channel(buzz_db::Scope::Channel(tenant.community(), channel))
                    .await,
                Err(buzz_db::DbError::ChannelNotFound(_))
            ),
            "{case}: a refused create left a channel row"
        );
    }
}
