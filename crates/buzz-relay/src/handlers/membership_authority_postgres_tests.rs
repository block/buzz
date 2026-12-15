//! Postgres-backed tests for channels that name a membership authority
//! (NIP-MA) through the real ingest path: creating one, what the relay then
//! publishes about it, and every route that would otherwise change its
//! membership. Nothing but the authority's own list (a later change) may.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, group_state_tags, http_auth, state};
use super::membership_authority::{AUTHORITY_IMMUTABLE, CREATE_WITH_MEMBERS};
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
pub(super) async fn try_publish(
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

pub(super) async fn count_events(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
    kind: i32,
) -> i64 {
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
pub(super) async fn added_notices(state: &AppState, tenant: &TenantContext, channel: Uuid) -> i64 {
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

pub(super) async fn member_rows(state: &AppState, tenant: &TenantContext, channel: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM channel_members WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_one(state.db.pool())
    .await
    .expect("count members")
}

pub(super) fn refused_with(result: Result<(), String>, reason: &str) {
    match result {
        Err(message) => assert!(message.contains(reason), "{message:?} lacks {reason:?}"),
        Ok(()) => panic!("accepted; expected {reason:?}"),
    }
}

/// Ingest a kind:9002 that `keys` signs for `channel` with `tags`.
pub(super) async fn try_edit(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    channel: Uuid,
    tags: &[&[&str]],
) -> Result<(), String> {
    let h = channel.to_string();
    let h_tag = ["h", h.as_str()];
    let mut all: Vec<&[&str]> = vec![&h_tag];
    all.extend_from_slice(tags);
    try_publish(state, tenant, keys, 9002, &all).await
}

async fn relay_admin(state: &AppState, tenant: &TenantContext) -> Keys {
    let admin = Keys::generate();
    state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(tenant.community()),
            &admin.public_key().to_hex(),
            "admin",
            None,
            &Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("seed relay admin");
    admin
}

/// A sealed channel on `state`, which must have the flag on.
async fn sealed_channel(state: &Arc<AppState>, tenant: &TenantContext, creator: &Keys) -> Uuid {
    let authority = Keys::generate().public_key().to_hex();
    let (channel, created) = try_create(
        state,
        tenant,
        creator,
        &[&["membership_authority", &authority]],
    )
    .await;
    created.expect("create a sealed channel");
    channel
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

/// Publishing a sealed channel's discovery events again, as every metadata
/// edit and repair does, succeeds and still writes no kind:39002: the relay
/// skips its own roster rather than trying and being refused by the store.
/// Mutation: drop the skip from `store_group_members_event` → RED (the store
/// refuses the roster and the emit fails).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn republishing_discovery_for_a_sealed_channel_succeeds_without_a_roster() {
    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-republish").await;
    let channel = sealed_channel(&on, &tenant, &Keys::generate()).await;
    crate::handlers::side_effects::emit_group_discovery_events(&tenant, &on, channel)
        .await
        .expect("republish discovery events");
    assert_eq!(count_events(&on, &tenant, channel, 39002).await, 0);
}

/// The create's side effects never invent a channel for an authority create
/// whose channel row cannot be read back: the fallback path would create an
/// ordinary channel with the creator as owner and no authority recorded. It
/// fails instead and writes nothing. Flag off, the same event takes the
/// fallback like any ordinary create.
/// Mutation: drop the authority check from the fallback in
/// `handle_create_group` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_create_fallback_never_makes_an_authority_channel_without_its_authority() {
    let on = with_flag(&state().await, true);
    let off = with_flag(&on, false);
    let tenant = community(&on, "authority-fallback").await;
    let creator = Keys::generate();
    let authority = Keys::generate().public_key().to_hex();
    let create = |name: &str| {
        EventBuilder::new(Kind::Custom(9007), "")
            .tags([
                Tag::parse(["h", &Uuid::new_v4().to_string()]).expect("h tag"),
                Tag::parse(["name", name]).expect("name tag"),
                Tag::parse(["membership_authority", &authority]).expect("tag"),
            ])
            .sign_with_keys(&creator)
            .expect("sign")
    };
    let channels = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM channels WHERE community_id = $1")
            .bind(tenant.community().as_uuid())
            .fetch_one(on.db.pool())
            .await
            .expect("count channels")
    };
    // The h tag names no channel: ingest did not create one for this event.
    let refused = crate::handlers::side_effects::handle_side_effects(
        &tenant,
        9007,
        &create("never-created"),
        &on,
        None,
        None,
    )
    .await;
    assert!(refused.is_err(), "the fallback created a channel");
    assert_eq!(channels().await, 0);
    crate::handlers::side_effects::handle_side_effects(
        &tenant,
        9007,
        &create("ordinary-fallback"),
        &off,
        None,
        None,
    )
    .await
    .expect("flag off: an ordinary create takes the fallback");
    assert_eq!(channels().await, 1);
}

/// The relay advertises `buzz-membership-authority` exactly while the flag is
/// on: it then creates authority channels and accepts their lists, and with
/// the flag off it does neither.
/// Mutation: advertise the extension unconditionally, or never → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn nip11_advertises_the_extension_only_while_the_flag_is_on() {
    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-nip11").await;
    for enabled in [true, false] {
        let state = with_flag(&on, enabled);
        let document = serde_json::to_value(
            crate::nip11::nip11_document(&state, tenant.host())
                .await
                .expect("NIP-11 document"),
        )
        .expect("serialize NIP-11");
        let extensions = document["supported_extensions"]
            .as_array()
            .expect("supported_extensions");
        assert_eq!(
            extensions.contains(&serde_json::json!(
                buzz_core::membership_authority::NIP11_EXTENSION
            )),
            enabled,
            "{extensions:?}"
        );
    }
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

/// No kind:9002 changes a channel's authority: the tag is refused on a
/// sealed channel whatever the flag says, and on an ordinary channel while
/// the flag is on (a relay that honors the NIP never lets a create-only tag
/// in by edit). With the flag off an ordinary channel ignores the tag, as it
/// does at create. Nothing is changed by the refused edit.
/// Mutation: drop the `membership_authority` refusal from the kind:9002
/// validation, or key it on the flag alone → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_edit_cannot_change_or_name_an_authority() {
    let on = with_flag(&state().await, true);
    let off = with_flag(&on, false);
    let tenant = community(&on, "authority-edit").await;
    let (creator, other) = (Keys::generate(), Keys::generate().public_key().to_hex());
    let admin = relay_admin(&on, &tenant).await;
    let sealed = sealed_channel(&on, &tenant, &creator).await;
    let (ordinary, created) = try_create(&on, &tenant, &creator, &[]).await;
    created.expect("ordinary channel");

    for state in [&on, &off] {
        refused_with(
            try_edit(
                state,
                &tenant,
                &admin,
                sealed,
                &[&["name", "renamed"], &["membership_authority", &other]],
            )
            .await,
            AUTHORITY_IMMUTABLE,
        );
    }
    refused_with(
        try_edit(
            &on,
            &tenant,
            &creator,
            ordinary,
            &[&["name", "renamed"], &["membership_authority", &other]],
        )
        .await,
        AUTHORITY_IMMUTABLE,
    );
    try_edit(
        &off,
        &tenant,
        &creator,
        ordinary,
        &[
            &["about", "still ordinary"],
            &["membership_authority", &other],
        ],
    )
    .await
    .expect("flag off: an ordinary channel ignores the tag");
    for (channel, expected) in [(sealed, true), (ordinary, false)] {
        let record = on
            .db
            .get_channel(buzz_db::Scope::Channel(tenant.community(), channel))
            .await
            .expect("channel");
        assert_eq!(record.membership_authority.is_some(), expected);
        assert_ne!(
            record.membership_authority,
            Some(hex::decode(&other).expect("hex")),
            "the refused edit changed the authority"
        );
    }
}

/// A relay admin cannot make a sealed channel a default channel: the
/// refusal names the cause, and the column stays off. The same edit on an
/// ordinary stream still works, so the refusal is keyed on the authority.
/// The settings write refuses it under the channel's lock, so the edit is
/// answered `invalid:` with the cause. Mutation: drop the guard from
/// `update_channel_on` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_sealed_channel_cannot_become_a_default_channel() {
    let on = with_flag(&state().await, true);
    let off = with_flag(&on, false);
    let tenant = community(&on, "authority-auto-join").await;
    let creator = Keys::generate();
    let admin = relay_admin(&on, &tenant).await;
    let sealed = sealed_channel(&on, &tenant, &creator).await;
    let (ordinary, created) = try_create(&on, &tenant, &creator, &[]).await;
    created.expect("ordinary channel");

    // Turning the flag off never unseals the channel.
    for state in [&on, &off] {
        refused_with(
            try_edit(state, &tenant, &admin, sealed, &[&["auto_join", "true"]]).await,
            buzz_db::channel::AUTO_JOIN_AUTHORITY_REFUSAL,
        );
    }
    let record = on
        .db
        .get_channel(buzz_db::Scope::Channel(tenant.community(), sealed))
        .await
        .expect("channel");
    assert!(!record.auto_join);
    try_edit(&on, &tenant, &admin, ordinary, &[&["auto_join", "true"]])
        .await
        .expect("an ordinary stream can still be a default channel");
}

/// Seed an active member row on `channel` that no writer would have made, so
/// the author passes the membership gate and only the authority rule can
/// refuse what follows.
async fn plant_owner(state: &AppState, tenant: &TenantContext, channel: Uuid, owner: &Keys) {
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
         VALUES ($1, $2, $3, 'owner')",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(owner.public_key().to_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("plant owner");
}

/// Put user, remove user, join and leave on a channel with an authority are
/// refused, whatever the flag says, for an author who passes the membership
/// gate (a planted owner) and for one who does not, and write nothing. The
/// same commands on an ordinary channel still work. A private channel keeps
/// its own refusal for a join request.
/// Mutation: drop the authority check from `ingest_event_in_mode` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn membership_commands_are_refused_on_a_sealed_channel() {
    let on = with_flag(&state().await, true);
    let off = with_flag(&on, false);
    let tenant = community(&on, "authority-membership").await;
    let creator = Keys::generate();
    let owner = Keys::generate();
    let person = Keys::generate().public_key().to_hex();
    let sealed_text = "restricted: membership in this channel is set by its membership authority";

    for channel_type in ["stream", "forum", "group"] {
        let authority = Keys::generate().public_key().to_hex();
        let (channel, created) = try_create(
            &on,
            &tenant,
            &creator,
            &[
                &["channel_type", channel_type],
                &["visibility", "open"],
                &["membership_authority", &authority],
            ],
        )
        .await;
        created.unwrap_or_else(|error| panic!("{channel_type}: {error}"));
        plant_owner(&on, &tenant, channel, &owner).await;
        let h = channel.to_string();

        for state in [&on, &off] {
            for author in [&owner, &creator] {
                for (kind, tags) in [
                    (9000, vec![vec!["h", &h], vec!["p", &person]]),
                    (9001, vec![vec!["h", &h], vec!["p", &person]]),
                    (9021, vec![vec!["h", &h]]),
                    (9022, vec![vec!["h", &h]]),
                ] {
                    let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
                    let result = try_publish(state, &tenant, author, kind, &tags).await;
                    // The creator is not a member: for kinds that need one
                    // the gate answers first, and either way nothing is
                    // written. The planted owner reaches the authority rule.
                    if std::ptr::eq(author, &owner) || kind == 9021 {
                        refused_with(result, sealed_text);
                    } else {
                        assert!(result.is_err(), "{channel_type} {kind}: {result:?}");
                    }
                }
            }
        }
        assert_eq!(
            member_rows(&on, &tenant, channel).await,
            1,
            "{channel_type}"
        );
    }

    // A private channel with an authority still takes no join request, and
    // keeps refusing everything else to its planted owner.
    let authority = Keys::generate().public_key().to_hex();
    let (private, created) = try_create(
        &on,
        &tenant,
        &creator,
        &[
            &["visibility", "private"],
            &["membership_authority", &authority],
        ],
    )
    .await;
    created.expect("private sealed channel");
    // A fresh key: the relay caches who belongs where, per person.
    let private_owner = Keys::generate();
    plant_owner(&on, &tenant, private, &private_owner).await;
    let h = private.to_string();
    refused_with(
        try_publish(
            &on,
            &tenant,
            &private_owner,
            9000,
            &[&["h", &h], &["p", &person]],
        )
        .await,
        sealed_text,
    );
    refused_with(
        try_publish(&on, &tenant, &private_owner, 9021, &[&["h", &h]]).await,
        "restricted: channel is private",
    );
    assert_eq!(member_rows(&on, &tenant, private).await, 1);

    // The control: an ordinary channel adds its member.
    let (ordinary, created) = try_create(&on, &tenant, &creator, &[&["visibility", "open"]]).await;
    created.expect("ordinary channel");
    let h = ordinary.to_string();
    try_publish(&on, &tenant, &creator, 9000, &[&["h", &h], &["p", &person]])
        .await
        .expect("an ordinary channel adds a member");
    assert_eq!(member_rows(&on, &tenant, ordinary).await, 2);
}

/// Every member row of `channel`: who, in what role, and whether removed.
async fn roster_rows(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
) -> Vec<(Vec<u8>, String, bool)> {
    sqlx::query_as(
        "SELECT pubkey, role::text, removed_at IS NOT NULL FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 ORDER BY pubkey",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_all(state.db.pool())
    .await
    .expect("member rows")
}

/// An agent's NIP-OA owner who is only a member can't remove the agent that
/// holds the owner role of a channel with an authority: not by a kind:9001,
/// nor by either removal write, and it is not promoted in the agent's place.
/// No row changes and no kind:39002 is written.
/// Mutation: drop the authority check from `remove_member_on` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agents_owner_cannot_remove_it_from_a_sealed_channel() {
    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-owner-removal").await;
    let scope = buzz_db::Scope::Home(tenant.community());
    let (agent, human) = (Keys::generate(), Keys::generate());
    let (agent_key, human_key) = (agent.public_key().to_bytes(), human.public_key().to_bytes());
    for key in [&agent_key, &human_key] {
        on.db
            .ensure_user(scope.clone(), key)
            .await
            .expect("ensure user");
    }
    assert!(on
        .db
        .set_agent_owner(scope, &agent_key, &human_key)
        .await
        .expect("record owner"));
    let channel = sealed_channel(&on, &tenant, &Keys::generate()).await;
    plant_owner(&on, &tenant, channel, &agent).await;
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
         VALUES ($1, $2, $3, 'member')",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(human_key.as_slice())
    .execute(on.db.pool())
    .await
    .expect("plant member");
    let before = roster_rows(&on, &tenant, channel).await;

    let h = channel.to_string();
    let target = agent.public_key().to_hex();
    let tags: &[&[&str]] = &[&["h", &h], &["p", &target]];
    refused_with(
        try_publish(&on, &tenant, &human, 9001, tags).await,
        buzz_core::membership_authority::MEMBERSHIP_SET_BY_AUTHORITY,
    );

    let channel_scope = buzz_db::Scope::Channel(tenant.community(), channel);
    let removal = EventBuilder::new(Kind::Custom(9001), "")
        .tags(
            tags.iter()
                .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
        )
        .sign_with_keys(&human)
        .expect("sign");
    for error in [
        on.db
            .remove_member(channel_scope.clone(), &agent_key, &human_key)
            .await
            .expect_err("remove_member"),
        on.db
            .remove_member_with_event(channel_scope, &agent_key, &removal, None)
            .await
            .expect_err("remove_member_with_event"),
    ] {
        assert!(
            error
                .to_string()
                .contains(buzz_core::membership_authority::MEMBERSHIP_SET_BY_AUTHORITY),
            "{error}"
        );
    }

    assert_eq!(roster_rows(&on, &tenant, channel).await, before);
    assert_eq!(count_events(&on, &tenant, channel, 39002).await, 0);
    assert_eq!(count_events(&on, &tenant, channel, 9001).await, 0);
}

/// A report resolved with `kick` on a channel with an authority is refused
/// before it is claimed: the report stays open, no action is recorded, the
/// member stays, and nothing falls back to a ban. A `kick` of the same report
/// shape on an ordinary channel still works.
/// Mutation: drop the guard from `resolve_report_with_enforcement` → the
/// DB-layer refusal turns it into a failed action and a claimed report → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_report_kick_is_refused_on_a_sealed_channel() {
    use crate::handlers::report_resolution::{resolve_report_with_enforcement, ResolutionError};

    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-kick").await;
    let creator = Keys::generate();
    let operator = Keys::generate().public_key().to_bytes().to_vec();
    let target = Keys::generate().public_key().to_bytes().to_vec();
    let sealed = sealed_channel(&on, &tenant, &creator).await;
    let (ordinary, created) = try_create(&on, &tenant, &creator, &[]).await;
    created.expect("ordinary channel");

    let mut reports = Vec::new();
    for channel in [sealed, ordinary] {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, 'member')",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .bind(&target)
        .execute(on.db.pool())
        .await
        .expect("plant member");
        let report: Uuid = sqlx::query_scalar(
            "INSERT INTO moderation_reports (community_id, report_event_id, reporter_pubkey, \
             target_kind, target_pubkey, channel_id, report_type) \
             VALUES ($1, $2, $3, 'pubkey', $4, $5, 'harassment') RETURNING id",
        )
        .bind(tenant.community().as_uuid())
        .bind(Uuid::new_v4().as_bytes().repeat(2))
        .bind(vec![0u8; 32])
        .bind(&target)
        .bind(channel)
        .fetch_one(on.db.pool())
        .await
        .expect("insert report");
        reports.push(report);
    }

    let resolve = |report: Uuid| {
        let on = on.clone();
        let tenant = tenant.clone();
        let operator = operator.clone();
        async move {
            let detail = on
                .db
                .admin_get_report(buzz_db::Scope::Fleet, report)
                .await
                .expect("load report")
                .expect("report exists");
            let result = resolve_report_with_enforcement(
                &on,
                &tenant,
                &detail,
                "kick",
                None,
                None,
                Uuid::new_v4(),
                &operator,
                "operator",
                "relay_operator",
            )
            .await;
            (result, detail)
        }
    };

    let (result, _) = resolve(reports[0]).await;
    assert!(
        matches!(&result, Err(ResolutionError::InvalidAction(m)) if m == buzz_core::membership_authority::MEMBERSHIP_SET_BY_AUTHORITY),
        "{result:?}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
        .bind(reports[0])
        .fetch_one(on.db.pool())
        .await
        .expect("report status");
    assert_eq!(status, "open", "the report stays open for another action");
    let actions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM relay_admin_actions WHERE report_id = $1")
            .bind(reports[0])
            .fetch_one(on.db.pool())
            .await
            .expect("count actions");
    assert_eq!(actions, 0);
    assert_eq!(member_rows(&on, &tenant, sealed).await, 1);
    let bans: i64 =
        sqlx::query_scalar("SELECT count(*) FROM community_bans WHERE community_id = $1")
            .bind(tenant.community().as_uuid())
            .fetch_one(on.db.pool())
            .await
            .expect("count bans");
    assert_eq!(bans, 0, "a refused kick is not turned into a ban");

    let (result, _) = resolve(reports[1]).await;
    result.expect("the same kick on an ordinary channel is enforced");
}

/// The discovery repair does not expect a relay-signed member list for a
/// channel with an authority: with its kind:39000 and kind:39001 in place it
/// is healthy, so reopening or sweeping it republishes nothing. Without its
/// kind:39000 it is repaired, and the repair signs no member list. An ordinary
/// channel missing only its member list is repaired.
/// Mutation: drop the kind:39002 exemption from the missing-discovery probe →
/// RED (the channel counts as missing forever).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn discovery_repair_expects_no_member_list_for_a_sealed_channel() {
    use crate::handlers::discovery_repair::republish_missing_discovery;

    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-discovery").await;
    let creator = Keys::generate();
    let relay = on.relay_keypair.public_key().to_bytes();
    let sealed = sealed_channel(&on, &tenant, &creator).await;
    let (ordinary, created) = try_create(&on, &tenant, &creator, &[]).await;
    created.expect("ordinary channel");
    sqlx::query(
        "UPDATE channels SET created_at = NOW() - INTERVAL '10 minutes' \
         WHERE community_id = $1 AND id = ANY($2)",
    )
    .bind(tenant.community().as_uuid())
    .bind(vec![sealed, ordinary])
    .execute(on.db.pool())
    .await
    .expect("backdate");
    let missing = |channel: Uuid| {
        let on = on.clone();
        let tenant = tenant.clone();
        async move {
            on.db
                .channel_missing_discovery(
                    buzz_db::Scope::Channel(tenant.community(), channel),
                    &relay,
                )
                .await
                .expect("probe")
        }
    };
    let swept = |channel: Uuid| {
        let on = on.clone();
        async move {
            let now = chrono::Utc::now();
            on.db
                .list_channels_missing_discovery(
                    buzz_db::Scope::Fleet,
                    &relay,
                    now - chrono::Duration::minutes(30),
                    now - chrono::Duration::minutes(1),
                    None,
                    10_000,
                )
                .await
                .expect("sweep read")
                .iter()
                .any(|row| row.channel_id == channel)
        }
    };

    assert!(
        !missing(sealed).await,
        "a sealed channel is not missing a list"
    );
    assert!(!swept(sealed).await);
    assert!(
        !republish_missing_discovery(&tenant, &on, sealed, "test")
            .await
            .expect("republish"),
        "nothing to publish"
    );

    sqlx::query("DELETE FROM events WHERE community_id = $1 AND channel_id = $2 AND kind = 39000")
        .bind(tenant.community().as_uuid())
        .bind(sealed)
        .execute(on.db.pool())
        .await
        .expect("drop metadata");
    assert!(missing(sealed).await);
    assert!(swept(sealed).await);
    assert!(republish_missing_discovery(&tenant, &on, sealed, "test")
        .await
        .expect("republish"));
    assert_eq!(count_events(&on, &tenant, sealed, 39000).await, 1);
    assert_eq!(count_events(&on, &tenant, sealed, 39002).await, 0);
    assert!(!missing(sealed).await);

    sqlx::query("DELETE FROM events WHERE community_id = $1 AND channel_id = $2 AND kind = 39002")
        .bind(tenant.community().as_uuid())
        .bind(ordinary)
        .execute(on.db.pool())
        .await
        .expect("drop roster");
    assert!(missing(ordinary).await);
    assert!(swept(ordinary).await);
}

/// Store a kind:39002 that `signer` signed for `channel`, as a list from the
/// channel's authority would be stored, and return its id. Written straight
/// into `events`: no ingest path stores an authority's list yet.
async fn store_member_list(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
    signer: &Keys,
) -> nostr::EventId {
    let list = EventBuilder::new(Kind::Custom(39002), "")
        .tags([Tag::identifier(channel.to_string())])
        .sign_with_keys(signer)
        .expect("sign list");
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
         channel_id, d_tag) VALUES ($1, $2, $3, now(), 39002, $4, '', $5, $6, $7)",
    )
    .bind(tenant.community().as_uuid())
    .bind(list.id.to_bytes().as_slice())
    .bind(signer.public_key().to_bytes().as_slice())
    .bind(serde_json::to_value(&list.tags).expect("tags"))
    .bind(list.sig.serialize().as_slice())
    .bind(channel)
    .bind(channel.to_string())
    .execute(state.db.pool())
    .await
    .expect("store list");
    list.id
}

/// No deletion removes the current member list of a channel with an
/// authority, though the sender may delete the event in any other channel:
/// not a kind:5 naming its id, not a kind:5 naming its coordinate, not a
/// kind:9005. The sender here owns the channel and signed the list, so only
/// the rule can refuse it. The same three deletions of the same list in an
/// ordinary channel are accepted.
/// Mutation: drop the check from the kind:5 `e` branch, the kind:5 `a`
/// branch, or the kind:9005 arm → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_sealed_channels_member_list_cannot_be_deleted() {
    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-deletion").await;
    let creator = Keys::generate();
    let owner = Keys::generate();
    let (ordinary, created) = try_create(&on, &tenant, &creator, &[&["visibility", "open"]]).await;
    created.expect("ordinary channel");
    let authority = owner.public_key().to_hex();
    let (sealed, created) = try_create(
        &on,
        &tenant,
        &creator,
        &[
            &["visibility", "open"],
            &["membership_authority", &authority],
        ],
    )
    .await;
    created.expect("sealed channel");
    for channel in [sealed, ordinary] {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, 'owner') ON CONFLICT DO NOTHING",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .bind(owner.public_key().to_bytes().as_slice())
        .execute(on.db.pool())
        .await
        .expect("plant owner");
    }
    let refusal = format!(
        "invalid: {}",
        super::membership_authority::MEMBER_LIST_UNDELETABLE
    );

    for (channel, sealed_channel) in [(sealed, true), (ordinary, false)] {
        let (h, coordinate) = (
            channel.to_string(),
            format!("39002:{}:{channel}", owner.public_key().to_hex()),
        );
        for attempt in 0..3 {
            // A fresh live list each time: an accepted deletion removes it.
            let list = store_member_list(&on, &tenant, channel, &owner)
                .await
                .to_hex();
            let (kind, tags): (u16, Vec<Vec<&str>>) = match attempt {
                0 => (5, vec![vec!["e", &list]]),
                1 => (5, vec![vec!["a", &coordinate]]),
                _ => (9005, vec![vec!["h", &h], vec!["e", &list]]),
            };
            let tags: Vec<&[&str]> = tags.iter().map(Vec::as_slice).collect();
            let result = try_publish(&on, &tenant, &owner, kind, &tags).await;
            if sealed_channel {
                refused_with(result, &refusal);
            } else {
                result.unwrap_or_else(|error| panic!("ordinary kind:{kind}: {error}"));
            }
        }
    }
}

/// Plant the authority's kind:39002 for `channel` as the relay would store
/// it (the event row alone: lists are accepted by a later change), live or
/// taken down.
pub(super) async fn plant_authority_list(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
    authority: &Keys,
    taken_down: bool,
) {
    let list = EventBuilder::new(Kind::Custom(39002), "")
        .tags([Tag::parse(["d", &channel.to_string()]).expect("d tag")])
        .sign_with_keys(authority)
        .expect("sign list");
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, \
         sig, channel_id, d_tag, deleted_at) \
         VALUES ($1, $2, $3, now(), 39002, '[]'::jsonb, '', $4, $5, $6, \
                 CASE WHEN $7 THEN now() END)",
    )
    .bind(tenant.community().as_uuid())
    .bind(list.id.as_bytes().as_slice())
    .bind(authority.public_key().to_bytes().as_slice())
    .bind(list.sig.serialize().as_slice())
    .bind(channel)
    .bind(channel.to_string())
    .bind(taken_down)
    .execute(state.db.pool())
    .await
    .expect("plant the list");
    // What accepting a list records on the channel row, taken down or not.
    sqlx::query(
        "UPDATE channels SET membership_authority_list_id = $3 \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(list.id.as_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("record the list");
}

async fn is_deleted(state: &AppState, tenant: &TenantContext, channel: Uuid) -> bool {
    sqlx::query_scalar(
        "SELECT deleted_at IS NOT NULL FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_one(state.db.pool())
    .await
    .expect("channel row")
}

/// A channel created with an authority has no owner until the authority's
/// first list, so until then its creator may delete it with a kind:9008, in a
/// private channel and an open one, though it is not a member. Nobody else
/// may, the authority included. Once the authority has signed a list for it,
/// live or taken down, only an owner can, so the creator is refused. An
/// ordinary channel is unchanged: a stranger is refused.
/// Mutation: drop the `creator_may_delete_authority_channel` arm from the
/// kind:9008 validator, or its `NOT EXISTS` list test, or its
/// `created_by` test → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_creator_may_delete_an_authority_channel_until_the_first_list() {
    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-creator-delete").await;
    let stranger = Keys::generate();
    let delete = |keys: &Keys, channel: Uuid| {
        let (on, tenant) = (on.clone(), tenant.clone());
        let keys = keys.clone();
        async move { try_publish(&on, &tenant, &keys, 9008, &[&["h", &channel.to_string()]]).await }
    };
    let make = |visibility: &'static str, creator: &Keys, authority: &Keys| {
        let (on, tenant) = (on.clone(), tenant.clone());
        let (creator, authority) = (creator.clone(), authority.clone());
        async move {
            let (channel, created) = try_create(
                &on,
                &tenant,
                &creator,
                &[
                    &["visibility", visibility],
                    &["membership_authority", &authority.public_key().to_hex()],
                ],
            )
            .await;
            created.expect("create an authority channel");
            channel
        }
    };

    // Before any list: the creator may, nobody else.
    for visibility in ["private", "open"] {
        let (creator, authority) = (Keys::generate(), Keys::generate());
        let channel = make(visibility, &creator, &authority).await;
        for (who, name) in [(&stranger, "a stranger"), (&authority, "the authority")] {
            let refused = delete(who, channel).await;
            assert!(refused.is_err(), "{visibility}: {name}: {refused:?}");
            assert!(!is_deleted(&on, &tenant, channel).await, "{name}");
        }
        delete(&creator, channel)
            .await
            .unwrap_or_else(|error| panic!("{visibility}: the creator deletes: {error}"));
        assert!(is_deleted(&on, &tenant, channel).await, "{visibility}");
    }

    // After the authority's first list, live or taken down: only an owner.
    for taken_down in [false, true] {
        let (creator, authority) = (Keys::generate(), Keys::generate());
        let channel = make("private", &creator, &authority).await;
        plant_authority_list(&on, &tenant, channel, &authority, taken_down).await;
        let refused = delete(&creator, channel).await;
        assert!(
            refused.is_err(),
            "taken down {taken_down}: the creator after a list: {refused:?}"
        );
        assert!(!is_deleted(&on, &tenant, channel).await);
    }

    // Another channel's list does not count, and an ordinary channel's
    // creator rule is its owner rule.
    let (creator, authority) = (Keys::generate(), Keys::generate());
    let other = make("private", &Keys::generate(), &authority).await;
    plant_authority_list(&on, &tenant, other, &authority, false).await;
    let channel = make("private", &creator, &authority).await;
    delete(&creator, channel)
        .await
        .expect("a list for another channel is not this channel's first list");
    let (ordinary, created) = try_create(&on, &tenant, &creator, &[]).await;
    created.expect("ordinary channel");
    assert!(delete(&stranger, ordinary).await.is_err());
    assert!(!is_deleted(&on, &tenant, ordinary).await);
}

/// A kind:9023 is not stored yet, in any channel and from any member: the
/// relay knows the kind but has no handler for it, so it is refused rather
/// than kept as a plain event.
/// Mutation: drop the refusal in `ingest_event_in_mode` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_membership_decision_is_not_accepted_yet() {
    let on = with_flag(&state().await, true);
    let tenant = community(&on, "authority-decision").await;
    let creator = Keys::generate();
    let (channel, created) = try_create(&on, &tenant, &creator, &[&["visibility", "open"]]).await;
    created.expect("channel");
    let h = channel.to_string();
    refused_with(
        try_publish(&on, &tenant, &creator, 9023, &[&["h", &h]]).await,
        super::membership_authority::DECISIONS_NOT_ACCEPTED,
    );
    assert_eq!(count_events(&on, &tenant, channel, 9023).await, 0);
}
