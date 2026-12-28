//! Postgres-backed tests for `g` tags at ingest (NOSTR.md, Mentionable
//! groups): while the relay's `mentionable_groups` switch is on, a message's,
//! edit's or forum post's `g` tag must name a mentionable group of the same
//! community. Other kinds, and every kind while the switch is off, leave `g`
//! alone.

use std::sync::Arc;

use buzz_auth::Scope as TokenScope;
use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{
    community, create_channel, edit_channel, http_auth, make_group, state,
};
use crate::handlers::groups::{GROUP_MENTION_INVALID, MAX_GROUP_MENTIONS};
use crate::handlers::ingest::{ingest_event, IngestAuth, IngestError};
use crate::state::AppState;

fn with_switch(state: &Arc<AppState>, on: bool) -> Arc<AppState> {
    let mut state = (**state).clone();
    let mut config = (*state.config).clone();
    config.mentionable_groups = on;
    state.config = Arc::new(config);
    Arc::new(state)
}

/// Ingest a kind `kind` event `keys` signs with `tags` under `auth`; `Err`
/// is its refusal.
async fn publish_as(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    auth: IngestAuth,
    kind: u16,
    tags: &[&[&str]],
) -> Result<String, String> {
    let tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).expect("tag"))
        .collect();
    let event = EventBuilder::new(Kind::Custom(kind), "hi @team")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign");
    let id = event.id.to_hex();
    match ingest_event(state, tenant, event, auth).await {
        Ok(result) if result.accepted => Ok(id),
        Ok(result) => Err(result.message),
        Err(IngestError::Rejected(message)) => Err(message),
        Err(error) => Err(format!("{error:?}")),
    }
}

async fn publish(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    kind: u16,
    tags: &[&[&str]],
) -> Result<String, String> {
    publish_as(state, tenant, keys, http_auth(keys), kind, tags).await
}

fn refused(result: Result<String, String>, what: &str) {
    assert_eq!(
        result.expect_err(what),
        format!("invalid: {GROUP_MENTION_INVALID}"),
        "{what}"
    );
}

/// With the switch on, a message, an edit and a forum post may mention a
/// mentionable group of their community. Every other `g` on those kinds is
/// refused with one exact reason: a group that is not mentionable or is
/// archived, another community's group, a stream, an unknown id, a value
/// that is not a canonical UUID. A channel-scoped token may name any
/// mentionable group, as it may `p` anyone. More than the cap is refused
/// too. A non-member gets the
/// membership refusal first. With the switch off, and on other kinds, `g`
/// is left alone.
/// Mutation: drop the switch skip, the kind gate, the
/// lookup or the cap from `check_group_mentions` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn g_tags_must_name_a_mentionable_group_of_the_community() {
    let base = state().await;
    let (off, on) = (with_switch(&base, false), with_switch(&base, true));
    let tenant = community(&base, "group-mentions").await;
    let owner = Keys::generate();
    let channel = create_channel(&on, &tenant, &owner, &[]).await;
    let h = channel.to_string();

    let team = make_group(&on, &tenant, &owner, &[]).await;
    edit_channel(&on, &tenant, &owner, team, &[&["mentionable", "true"]])
        .await
        .expect("mentionable");
    let quiet = make_group(&on, &tenant, &owner, &[]).await;
    let archived = make_group(&on, &tenant, &owner, &[]).await;
    edit_channel(&on, &tenant, &owner, archived, &[&["mentionable", "true"]])
        .await
        .expect("mentionable");
    edit_channel(&on, &tenant, &owner, archived, &[&["archived", "true"]])
        .await
        .expect("archive");
    let elsewhere = community(&base, "group-mentions-elsewhere").await;
    let foreign = make_group(&on, &elsewhere, &owner, &[]).await;
    edit_channel(
        &on,
        &elsewhere,
        &owner,
        foreign,
        &[&["mentionable", "true"]],
    )
    .await
    .expect("mentionable elsewhere");
    let team_id = team.to_string();
    let quiet_id = quiet.to_string();

    // Accepted: messages (kind:9 and kind:40002), a second mention of the
    // same group, an edit, a forum post.
    let message = publish(&on, &tenant, &owner, 9, &[&["h", &h], &["g", &team_id]])
        .await
        .expect("a mentionable group");
    publish(&on, &tenant, &owner, 40002, &[&["h", &h], &["g", &team_id]])
        .await
        .expect("a kind:40002 message");
    publish(
        &on,
        &tenant,
        &owner,
        9,
        &[&["h", &h], &["g", &team_id], &["g", &team_id]],
    )
    .await
    .expect("the same group twice");
    publish(
        &on,
        &tenant,
        &owner,
        40003,
        &[&["h", &h], &["e", &message], &["g", &team_id]],
    )
    .await
    .expect("an edit mentioning the group");
    let forum = create_channel(&on, &tenant, &owner, &[&["channel_type", "forum"]]).await;
    let post = publish(
        &on,
        &tenant,
        &owner,
        45001,
        &[&["h", &forum.to_string()], &["g", &team_id]],
    )
    .await
    .expect("a forum post mentioning the group");
    publish(
        &on,
        &tenant,
        &owner,
        45003,
        &[&["h", &forum.to_string()], &["e", &post], &["g", &team_id]],
    )
    .await
    .expect("a forum comment mentioning the group");
    refused(
        publish(
            &on,
            &tenant,
            &owner,
            45003,
            &[&["h", &forum.to_string()], &["e", &post], &["g", &quiet_id]],
        )
        .await,
        "a forum comment naming an unmentionable group",
    );

    for (id, what) in [
        (quiet_id.clone(), "not mentionable"),
        (archived.to_string(), "archived"),
        (foreign.to_string(), "another community"),
        (channel.to_string(), "a stream"),
        (Uuid::new_v4().to_string(), "unknown"),
        ("team".to_owned(), "not a UUID"),
        (team.simple().to_string(), "not canonical"),
    ] {
        refused(
            publish(
                &on,
                &tenant,
                &owner,
                9,
                &[&["h", &h], &["g", &team_id], &["g", &id]],
            )
            .await,
            what,
        );
    }
    refused(
        publish(
            &on,
            &tenant,
            &owner,
            40003,
            &[&["h", &h], &["e", &message], &["g", &quiet_id]],
        )
        .await,
        "an edit naming an unmentionable group",
    );

    // A token limited to the channel may name a group outside it, as it may
    // `p` anyone.
    let scoped = IngestAuth::Nip42 {
        pubkey: owner.public_key(),
        scopes: vec![TokenScope::MessagesWrite, TokenScope::ChannelsRead],
        channel_ids: Some(vec![channel]),
        conn_id: Uuid::new_v4(),
        issuer: None,
    };
    publish_as(
        &on,
        &tenant,
        &owner,
        scoped,
        9,
        &[&["h", &h], &["g", &team_id]],
    )
    .await
    .expect("a group outside the token");

    // A non-member of a private channel gets the membership refusal first,
    // whatever the `g`.
    let private = create_channel(&on, &tenant, &owner, &[&["visibility", "private"]]).await;
    let outsider = Keys::generate();
    let not_member = publish(
        &on,
        &tenant,
        &outsider,
        9,
        &[&["h", &private.to_string()], &["g", &quiet_id]],
    )
    .await
    .expect_err("a non-member");
    assert!(!not_member.contains(GROUP_MENTION_INVALID), "{not_member}");

    let many: Vec<String> = (0..=MAX_GROUP_MENTIONS)
        .map(|_| Uuid::new_v4().to_string())
        .collect();
    let mut tags: Vec<[&str; 2]> = vec![["h", &h]];
    tags.extend(many.iter().map(|id| ["g", id.as_str()]));
    let tags: Vec<&[&str]> = tags.iter().map(|tag| &tag[..]).collect();
    assert_eq!(
        publish(&on, &tenant, &owner, 9, &tags).await,
        Err(format!(
            "invalid: at most {MAX_GROUP_MENTIONS} groups may be mentioned in one event"
        ))
    );

    // A scheduled message is checked when it is scheduled.
    let scheduled = |group: &str| {
        EventBuilder::new(Kind::Custom(9), "later @team")
            .tags([
                Tag::parse(["h", &h]).unwrap(),
                Tag::parse(["g", group]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap()
    };
    let check = |group: &str| {
        let event = scheduled(group);
        let on = on.clone();
        let tenant = tenant.clone();
        let auth = http_auth(&owner);
        async move {
            crate::handlers::ingest::check_scheduled_message(&on, &on.tracer, &tenant, event, auth)
                .await
        }
    };
    assert!(check(&team_id).await.is_ok(), "a mentionable group");
    assert!(
        matches!(
            check(&quiet_id).await,
            Err(IngestError::Rejected(message)) if message == format!("invalid: {GROUP_MENTION_INVALID}")
        ),
        "an unmentionable group at schedule time"
    );

    // Switch off: `g` mentions nobody, so it is left alone.
    for id in [quiet_id.as_str(), "team"] {
        publish(&off, &tenant, &owner, 9, &[&["h", &h], &["g", id]])
            .await
            .expect("switch off leaves g alone");
    }
    // A channel kind that mentions nobody keeps `g` for its own use.
    edit_channel(
        &on,
        &tenant,
        &owner,
        channel,
        &[&["about", "plans"], &["g", "u4pruydqqvj"]],
    )
    .await
    .expect("kind:9002 keeps g");
    // A global kind keeps it too, for example for a NIP-52 geohash.
    for state in [&off, &on] {
        publish(state, &tenant, &owner, 1, &[&["g", "u4pruydqqvj"]])
            .await
            .expect("a geohash on a global kind");
    }
}

/// A DM takes `g` like any channel, as it takes `p`: a message there may
/// mention a mentionable group, and anything else is refused with the same
/// reason. Push and reads still read the DM's members only, so a group
/// mention there reaches only the members of that DM (NOSTR.md).
/// Mutation: skip `check_group_mentions` for DMs → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_dm_takes_group_mentions_like_any_channel() {
    let on = with_switch(&state().await, true);
    let tenant = community(&on, "group-mentions-dm").await;
    let owner = Keys::generate();
    let dm = create_channel(&on, &tenant, &owner, &[]).await;
    sqlx::query("UPDATE channels SET channel_type='dm' WHERE community_id=$1 AND id=$2")
        .bind(tenant.community().as_uuid())
        .bind(dm)
        .execute(on.db.pool())
        .await
        .unwrap();
    let team = make_group(&on, &tenant, &owner, &[]).await;
    edit_channel(&on, &tenant, &owner, team, &[&["mentionable", "true"]])
        .await
        .expect("mentionable");
    let quiet = make_group(&on, &tenant, &owner, &[]).await;
    let h = dm.to_string();

    publish(
        &on,
        &tenant,
        &owner,
        9,
        &[&["h", &h], &["g", &team.to_string()]],
    )
    .await
    .expect("a mentionable group in a DM");
    refused(
        publish(
            &on,
            &tenant,
            &owner,
            9,
            &[&["h", &h], &["g", &quiet.to_string()]],
        )
        .await,
        "a group that does not take mentions, in a DM",
    );
}
