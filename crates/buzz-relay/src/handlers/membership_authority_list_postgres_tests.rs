//! Postgres-backed tests for the authority's member list (NIP-MA) through the
//! real ingest path: accepting it, applying it, and everything the relay then
//! says and enforces about the channel's membership.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, group_state_tags, http_auth, state};
use super::membership_authority_postgres_tests::{
    count_events, member_rows, refused_with, with_flag,
};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

pub(super) fn now() -> u64 {
    Timestamp::now().as_secs()
}

/// A channel whose authority is a key the test holds.
pub(super) struct Sealed {
    pub(super) authority: Keys,
    pub(super) creator: Keys,
    pub(super) channel: Uuid,
}

/// Create a private stream that names a fresh authority, with the flag on.
pub(super) async fn sealed(state: &Arc<AppState>, tenant: &TenantContext) -> Sealed {
    sealed_of(state, tenant, "stream", "private").await
}

pub(super) async fn sealed_of(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel_type: &str,
    visibility: &str,
) -> Sealed {
    let creator = Keys::generate();
    let authority = Keys::generate();
    let channel = super::group_state_postgres_tests::create_channel(
        state,
        tenant,
        &creator,
        &[
            &["channel_type", channel_type],
            &["visibility", visibility],
            &["membership_authority", &authority.public_key().to_hex()],
        ],
    )
    .await;
    Sealed {
        authority,
        creator,
        channel,
    }
}

pub(super) fn key() -> String {
    Keys::generate().public_key().to_hex()
}

/// The authority's list for `sealed`, dated `at`, naming `members`.
pub(super) fn list(
    tenant: &TenantContext,
    sealed: &Sealed,
    at: u64,
    members: &[(&str, &str)],
) -> Event {
    list_signed(tenant, sealed, &sealed.authority, at, members, |_| {})
}

/// [`list`] signed by `signer`, with `edit` applied to the tags.
pub(super) fn list_signed(
    tenant: &TenantContext,
    sealed: &Sealed,
    signer: &Keys,
    at: u64,
    members: &[(&str, &str)],
    edit: impl FnOnce(&mut Vec<Vec<String>>),
) -> Event {
    let mut tags: Vec<Vec<String>> = vec![
        vec!["d".into(), sealed.channel.to_string()],
        vec!["t".into(), "stream".into()],
        vec!["P".into(), sealed.creator.public_key().to_hex()],
        vec!["community".into(), tenant.community().as_uuid().to_string()],
    ];
    for (member, role) in members {
        tags.push(vec![
            "p".into(),
            (*member).into(),
            String::new(),
            (*role).into(),
        ]);
    }
    edit(&mut tags);
    EventBuilder::new(Kind::Custom(39002), "")
        .tags(tags.into_iter().map(|tag| Tag::parse(tag).expect("tag")))
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(signer)
        .expect("sign list")
}

/// Ingest `event` as `signer`; `Err` carries the refusal.
pub(super) async fn publish(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    signer: &Keys,
    event: Event,
) -> Result<(), String> {
    match ingest_event(state, tenant, event, http_auth(signer)).await {
        Ok(result) if result.accepted => Ok(()),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// Post a kind:9 message to `channel` as `keys`.
pub(super) async fn post(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    channel: Uuid,
    text: &str,
) -> Result<(), String> {
    let event = EventBuilder::new(Kind::Custom(9), text)
        .tags([Tag::parse(["h", &channel.to_string()]).expect("h tag")])
        .sign_with_keys(keys)
        .expect("sign message");
    publish(state, tenant, keys, event).await
}

/// Active members as (hex key, role), in key order.
pub(super) async fn roster(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
) -> Vec<(String, String)> {
    sqlx::query_as::<_, (Vec<u8>, String)>(
        "SELECT pubkey, role::text FROM channel_members WHERE community_id = $1 \
         AND channel_id = $2 AND removed_at IS NULL ORDER BY pubkey",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_all(state.db.pool())
    .await
    .expect("roster")
    .into_iter()
    .map(|(pubkey, role)| (hex::encode(pubkey), role))
    .collect()
}

/// The live kind:39002 events of `channel` as (signer hex, id).
pub(super) async fn lists_of(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
) -> Vec<(String, Vec<u8>)> {
    sqlx::query_as::<_, (Vec<u8>, Vec<u8>)>(
        "SELECT pubkey, id FROM events WHERE community_id = $1 AND channel_id = $2 \
         AND kind = 39002 AND deleted_at IS NULL ORDER BY created_at",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_all(state.db.pool())
    .await
    .expect("lists")
    .into_iter()
    .map(|(pubkey, id)| (hex::encode(pubkey), id))
    .collect()
}

/// The whole story: the authority (not a member, not the creator) publishes
/// a list, the relay accepts it and the channel's membership is the list.
/// Listed members post, an unlisted key cannot, a newer list removes someone
/// and that person can post no more, and the relay's own copy of the roster
/// is the authority's event.
/// Mutation: drop the carve-out for kind:39002 at the relay-only gate, or the
/// `accept_list` route, → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_authority_publishes_a_list_and_the_channel_follows_it() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, member, outsider) = (Keys::generate(), Keys::generate(), Keys::generate());
    let t = now();

    // Before a list the channel has no members.
    assert_eq!(member_rows(&state, &tenant, sealed.channel).await, 0);
    refused_with(
        post(&state, &tenant, &member, sealed.channel, "early").await,
        "restricted",
    );

    let first = list(
        &tenant,
        &sealed,
        t - 100,
        &[
            (&owner.public_key().to_hex(), "owner"),
            (&member.public_key().to_hex(), "member"),
        ],
    );
    publish(&state, &tenant, &sealed.authority, first.clone())
        .await
        .expect("the authority's list is accepted");
    let mut expected = vec![
        (owner.public_key().to_hex(), "owner".to_string()),
        (member.public_key().to_hex(), "member".to_string()),
    ];
    expected.sort();
    assert_eq!(roster(&state, &tenant, sealed.channel).await, expected);
    assert_eq!(
        lists_of(&state, &tenant, sealed.channel).await,
        vec![(
            sealed.authority.public_key().to_hex(),
            first.id.as_bytes().to_vec()
        )],
        "the authority's list is the channel's only list"
    );

    post(&state, &tenant, &member, sealed.channel, "hello")
        .await
        .expect("a listed member posts");
    refused_with(
        post(&state, &tenant, &outsider, sealed.channel, "hi").await,
        "restricted",
    );

    let second = list(
        &tenant,
        &sealed,
        t - 50,
        &[(&owner.public_key().to_hex(), "owner")],
    );
    publish(&state, &tenant, &sealed.authority, second.clone())
        .await
        .expect("a newer list is accepted");
    assert_eq!(
        roster(&state, &tenant, sealed.channel).await,
        vec![(owner.public_key().to_hex(), "owner".to_string())]
    );
    refused_with(
        post(&state, &tenant, &member, sealed.channel, "still here?").await,
        "restricted",
    );
    assert_eq!(
        lists_of(&state, &tenant, sealed.channel).await,
        vec![(
            sealed.authority.public_key().to_hex(),
            second.id.as_bytes().to_vec()
        )]
    );
    // The relay signed no roster of its own for the channel at any point.
    assert_eq!(
        count_events(&state, &tenant, sealed.channel, 39002).await,
        1
    );
}

/// Every kind:39002 that is not the channel's authority list keeps the
/// refusal a client always got for the relay's kind, and a list the accept
/// rule refuses stores nothing: wrong signer, an ordinary channel, a channel
/// that does not exist, a channel in no community of ours, another channel,
/// community, type or creator in the tags, a list with no owner, from the
/// future, older than or equal to the current one.
/// Mutation: drop the signer check in `list_channel`, or any pin field in
/// the DB call → the matching row goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_the_authoritys_accepted_list_is_stored() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-refusals").await;
    let other_tenant = community(&state, "authority-list-other").await;
    let sealed = sealed(&state, &tenant).await;
    let other = sealed_of(&state, &tenant, "stream", "private").await;
    let ordinary_creator = Keys::generate();
    let ordinary =
        super::group_state_postgres_tests::create_channel(&state, &tenant, &ordinary_creator, &[])
            .await;
    let owner = key();
    let t = now();
    let current = list(&tenant, &sealed, t - 100, &[(&owner, "owner")]);
    publish(&state, &tenant, &sealed.authority, current.clone())
        .await
        .expect("seed list");
    let roster_before = roster(&state, &tenant, sealed.channel).await;
    let lists_before = lists_of(&state, &tenant, sealed.channel).await;

    let stranger = Keys::generate();
    let members: &[(&str, &str)] = &[(&owner, "owner"), (&key(), "member")];
    let relay_only = "restricted: relay-only kind";
    let set = |name: &'static str, value: String| {
        move |tags: &mut Vec<Vec<String>>| {
            for tag in tags.iter_mut().filter(|tag| tag[0] == name) {
                tag[1] = value.clone();
            }
        }
    };
    let ordinary_target = Sealed {
        authority: sealed.authority.clone(),
        creator: ordinary_creator.clone(),
        channel: ordinary,
    };
    let missing_target = Sealed {
        authority: sealed.authority.clone(),
        creator: sealed.creator.clone(),
        channel: Uuid::new_v4(),
    };
    type Case<'a> = (
        &'a str,
        &'a Arc<AppState>,
        &'a TenantContext,
        Keys,
        Event,
        &'a str,
    );
    let cases: Vec<Case<'_>> = vec![
        (
            "signed by someone else",
            &state,
            &tenant,
            stranger.clone(),
            list_signed(&tenant, &sealed, &stranger, t - 50, members, |_| {}),
            relay_only,
        ),
        (
            "an ordinary channel",
            &state,
            &tenant,
            sealed.authority.clone(),
            list(&tenant, &ordinary_target, t - 50, members),
            relay_only,
        ),
        (
            "a channel that does not exist",
            &state,
            &tenant,
            sealed.authority.clone(),
            list(&tenant, &missing_target, t - 50, members),
            relay_only,
        ),
        (
            "another community",
            &state,
            &other_tenant,
            sealed.authority.clone(),
            list(&tenant, &sealed, t - 50, members),
            relay_only,
        ),
        (
            "two d tags",
            &state,
            &tenant,
            sealed.authority.clone(),
            list_signed(
                &tenant,
                &sealed,
                &sealed.authority,
                t - 50,
                members,
                |tags| tags.push(vec!["d".into(), other.channel.to_string()]),
            ),
            relay_only,
        ),
        (
            "another community in the tag",
            &state,
            &tenant,
            sealed.authority.clone(),
            list_signed(
                &tenant,
                &sealed,
                &sealed.authority,
                t - 50,
                members,
                set("community", Uuid::new_v4().to_string()),
            ),
            "invalid:",
        ),
        (
            "another type in the tag",
            &state,
            &tenant,
            sealed.authority.clone(),
            list_signed(
                &tenant,
                &sealed,
                &sealed.authority,
                t - 50,
                members,
                set("t", "forum".into()),
            ),
            "invalid:",
        ),
        (
            "another creator in the tag",
            &state,
            &tenant,
            sealed.authority.clone(),
            list_signed(
                &tenant,
                &sealed,
                &sealed.authority,
                t - 50,
                members,
                set("P", key()),
            ),
            "invalid:",
        ),
        (
            "no owner",
            &state,
            &tenant,
            sealed.authority.clone(),
            list(&tenant, &sealed, t - 50, &[(&owner, "member")]),
            "invalid:",
        ),
        (
            "from the future",
            &state,
            &tenant,
            sealed.authority.clone(),
            list(&tenant, &sealed, t + 700, members),
            "invalid:",
        ),
        (
            "older than the current list",
            &state,
            &tenant,
            sealed.authority.clone(),
            list(&tenant, &sealed, t - 200, members),
            "invalid:",
        ),
        (
            "the current list again",
            &state,
            &tenant,
            sealed.authority.clone(),
            current.clone(),
            "invalid:",
        ),
    ];
    for (label, via_state, via_tenant, signer, event, reason) in cases {
        let result = publish(via_state, via_tenant, &signer, event).await;
        match result {
            Err(message) => assert!(
                message.contains(reason),
                "{label}: {message:?} lacks {reason:?}"
            ),
            Ok(()) => panic!("{label}: accepted"),
        }
        assert_eq!(
            roster(&state, &tenant, sealed.channel).await,
            roster_before,
            "{label}"
        );
        assert_eq!(
            lists_of(&state, &tenant, sealed.channel).await,
            lists_before,
            "{label}"
        );
    }
    // The ordinary channel keeps only its own roster.
    assert_eq!(member_rows(&state, &tenant, ordinary).await, 1);

    // A deleted channel takes no list.
    sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(sealed.channel)
        .execute(state.db.pool())
        .await
        .expect("delete channel");
    refused_with(
        publish(
            &state,
            &tenant,
            &sealed.authority,
            list(&tenant, &sealed, t - 10, members),
        )
        .await,
        relay_only,
    );
}

/// The state a refused list must leave alone: the roster, the stored lists
/// and the channel's kind:39000, which names the authority.
async fn channel_state(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
) -> (
    Vec<(String, String)>,
    Vec<(String, Vec<u8>)>,
    Vec<Vec<String>>,
) {
    (
        roster(state, tenant, channel).await,
        lists_of(state, tenant, channel).await,
        group_state_tags(state, tenant, channel, 39000).await,
    )
}

/// A list that names another key or `none` as the next authority is a
/// handoff, which the relay does not apply yet. It is refused whole, with
/// the same text for both: no membership, no stored list and no change to
/// the channel's kind:39000, and the authority's next ordinary list is
/// still accepted.
/// Mutation: remove the `Handoff` guard in `apply_authority_list` (or map it
/// to anything but the refusal) → both rows go RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_is_refused_whole_and_changes_nothing() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-handoff").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, member) = (key(), key());
    let t = now();
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(&tenant, &sealed, t - 100, &[(&owner, "owner")]),
    )
    .await
    .expect("seed list");
    let before = channel_state(&state, &tenant, sealed.channel).await;
    let metadata = &before.2;
    assert!(
        metadata.iter().any(|tag| tag[..]
            == [
                "membership_authority",
                &sealed.authority.public_key().to_hex()
            ]),
        "kind:39000 names the authority: {metadata:?}"
    );

    let next = key();
    for (label, value) in [("another key", next.as_str()), ("none", "none")] {
        // A list that, accepted, would add a member and change the roster.
        let handoff = list_signed(
            &tenant,
            &sealed,
            &sealed.authority,
            t - 50,
            &[(&owner, "owner"), (&member, "member")],
            |tags| tags.push(vec!["membership_authority".into(), value.into()]),
        );
        refused_with(
            publish(&state, &tenant, &sealed.authority, handoff).await,
            "restricted: changing a membership authority is not supported yet",
        );
        assert_eq!(
            channel_state(&state, &tenant, sealed.channel).await,
            before,
            "{label}"
        );
        assert_eq!(member_rows(&state, &tenant, sealed.channel).await, 1);
    }

    // The channel still has its authority: its next ordinary list applies.
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 40,
            &[(&owner, "owner"), (&member, "member")],
        ),
    )
    .await
    .expect("the authority still publishes lists");
    assert_eq!(member_rows(&state, &tenant, sealed.channel).await, 2);
}

/// A tag naming the channel's current authority changes nothing, so the list
/// is an ordinary one and is applied.
/// Mutation: treat every `membership_authority` tag as a handoff → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_tag_naming_the_current_authority_is_an_ordinary_list() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-same-tag").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, member) = (key(), key());
    let t = now();
    let tagged = list_signed(
        &tenant,
        &sealed,
        &sealed.authority,
        t - 50,
        &[(&owner, "owner"), (&member, "member")],
        |tags| {
            tags.push(vec![
                "membership_authority".into(),
                sealed.authority.public_key().to_hex(),
            ])
        },
    );
    publish(&state, &tenant, &sealed.authority, tagged.clone())
        .await
        .expect("a list naming the current authority is accepted");
    let mut expected = vec![
        (owner.clone(), "owner".to_string()),
        (member.clone(), "member".to_string()),
    ];
    expected.sort();
    assert_eq!(roster(&state, &tenant, sealed.channel).await, expected);
    assert_eq!(
        lists_of(&state, &tenant, sealed.channel).await,
        vec![(
            sealed.authority.public_key().to_hex(),
            tagged.id.as_bytes().to_vec()
        )]
    );
    let metadata = group_state_tags(&state, &tenant, sealed.channel, 39000).await;
    assert!(
        metadata.iter().any(|tag| tag[..]
            == [
                "membership_authority",
                &sealed.authority.public_key().to_hex()
            ]),
        "the channel keeps its authority: {metadata:?}"
    );
}

/// A list with two `membership_authority` tags, or one that is not a
/// lowercase hex key or `none`, is malformed: refused with the reason, and
/// nothing is written, even when both tags name the current authority.
/// Mutation: let `parse_list` take the first tag and ignore the rest → the
/// two-tag row goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_with_a_malformed_authority_tag_is_refused() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-bad-tag").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, member) = (key(), key());
    let t = now();
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(&tenant, &sealed, t - 100, &[(&owner, "owner")]),
    )
    .await
    .expect("seed list");
    let before = channel_state(&state, &tenant, sealed.channel).await;
    let own = sealed.authority.public_key().to_hex();
    let tag = |value: &str| vec!["membership_authority".to_string(), value.to_string()];
    let cases: Vec<(&str, Vec<Vec<String>>)> = vec![
        ("two tags naming the authority", vec![tag(&own), tag(&own)]),
        ("two tags, one a handoff", vec![tag(&own), tag("none")]),
        ("an uppercase key", vec![tag(&own.to_uppercase())]),
        ("not a key", vec![tag("nonsense")]),
        ("no value", vec![vec!["membership_authority".to_string()]]),
    ];
    for (label, tags) in cases {
        let event = list_signed(
            &tenant,
            &sealed,
            &sealed.authority,
            t - 50,
            &[(&owner, "owner"), (&member, "member")],
            |all| all.extend(tags),
        );
        refused_with(
            publish(&state, &tenant, &sealed.authority, event).await,
            "invalid: list may have at most one membership_authority tag holding a lowercase hex key or none",
        );
        assert_eq!(
            channel_state(&state, &tenant, sealed.channel).await,
            before,
            "{label}"
        );
    }
}

/// An archived channel takes the authority's list: the authority can still
/// remove someone, or name a new owner who can unarchive it.
/// Mutation: refuse lists in an archived channel → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_archived_channel_accepts_the_authoritys_list() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-archived").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, member) = (key(), key());
    let t = now();
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 100,
            &[(&owner, "owner"), (&member, "member")],
        ),
    )
    .await
    .expect("first list");
    state
        .db
        .archive_channel(buzz_db::Scope::Channel(tenant.community(), sealed.channel))
        .await
        .expect("archive");
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(&tenant, &sealed, t - 50, &[(&owner, "owner")]),
    )
    .await
    .expect("an archived channel takes a list");
    assert_eq!(
        roster(&state, &tenant, sealed.channel).await,
        vec![(owner, "owner".to_string())]
    );
}

/// Kind:44100 or 44101 notices that name `channel` and `target`.
async fn notices(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
    target: &str,
    kind: i32,
) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE community_id = $1 AND kind = $2 \
         AND tags @> $3::jsonb AND tags @> $4::jsonb",
    )
    .bind(tenant.community().as_uuid())
    .bind(kind)
    .bind(serde_json::json!([["h", channel.to_string()]]))
    .bind(serde_json::json!([["p", target]]))
    .fetch_one(state.db.pool())
    .await
    .expect("count notices")
}

/// The kind:40099 system messages of `channel` of type `kind_name`.
async fn system_notices(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
    kind_name: &str,
) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id = $2 \
         AND kind = 40099 AND content::jsonb ->> 'type' = $3",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(kind_name)
    .fetch_one(state.db.pool())
    .await
    .expect("count system messages")
}

/// A list fires the notices the individual changes would: a joined notice
/// and a kind:44100 for each person added or given another role, a removed
/// notice and a kind:44101 for each person dropped. A renewal fires nothing,
/// and a list the accept rule refuses fires nothing. The relay re-signs
/// kind:39001 with the list's admins and owners each time a list changes the
/// roster, and signs no kind:39002 of its own.
/// Mutation: drop the `announce_authority_list` call, its removal half, its
/// role-change half or its discovery re-sign → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_fires_the_notices_of_the_changes_it_stands_for() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-notices").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, admin, member, dropped) = (key(), key(), key(), key());
    let t = now();
    let channel = sealed.channel;

    // No notice for the channel at creation: nobody was added.
    assert_eq!(
        system_notices(&state, &tenant, channel, "member_joined").await,
        0
    );

    let first = list(
        &tenant,
        &sealed,
        t - 100,
        &[
            (&owner, "owner"),
            (&admin, "admin"),
            (&member, "member"),
            (&dropped, "member"),
        ],
    );
    publish(&state, &tenant, &sealed.authority, first)
        .await
        .expect("first list");
    for person in [&owner, &admin, &member, &dropped] {
        assert_eq!(
            notices(&state, &tenant, channel, person, 44100).await,
            1,
            "{person}"
        );
    }
    assert_eq!(
        system_notices(&state, &tenant, channel, "member_joined").await,
        4
    );
    let admins =
        super::group_state_postgres_tests::group_state_tags(&state, &tenant, channel, 39001).await;
    let mut admin_keys: Vec<&str> = admins
        .iter()
        .filter(|tag| tag[0] == "p")
        .map(|tag| tag[1].as_str())
        .collect();
    admin_keys.sort();
    let mut expected = vec![owner.as_str(), admin.as_str()];
    expected.sort();
    assert_eq!(admin_keys, expected, "kind:39001 follows the list");

    // A renewal changes nobody: nothing fires.
    let renewal = list(
        &tenant,
        &sealed,
        t - 90,
        &[
            (&owner, "owner"),
            (&admin, "admin"),
            (&member, "member"),
            (&dropped, "member"),
        ],
    );
    let live_ids = || async {
        sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT id FROM events WHERE community_id = $1 AND channel_id = $2 \
             AND kind IN (39000, 39001) AND deleted_at IS NULL ORDER BY id",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .fetch_all(state.db.pool())
        .await
        .expect("live discovery events")
    };
    let discovery_before = live_ids().await;
    publish(&state, &tenant, &sealed.authority, renewal.clone())
        .await
        .expect("renewal");
    assert_eq!(
        live_ids().await,
        discovery_before,
        "a renewal re-signs nothing"
    );
    assert_eq!(
        system_notices(&state, &tenant, channel, "member_joined").await,
        4
    );
    assert_eq!(notices(&state, &tenant, channel, &member, 44100).await, 1);
    // The same list again is refused and fires nothing.
    assert!(publish(&state, &tenant, &sealed.authority, renewal)
        .await
        .is_err());
    assert_eq!(
        system_notices(&state, &tenant, channel, "member_joined").await,
        4
    );

    // A role change and a removal. A system message is keyed by its content
    // and second, as for a kind:9000, so the second list comes a second later.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let second = list(
        &tenant,
        &sealed,
        t - 50,
        &[(&owner, "owner"), (&admin, "member"), (&member, "admin")],
    );
    publish(&state, &tenant, &sealed.authority, second)
        .await
        .expect("second list");
    assert_eq!(
        system_notices(&state, &tenant, channel, "member_joined").await,
        6
    );
    assert_eq!(notices(&state, &tenant, channel, &admin, 44100).await, 2);
    assert_eq!(notices(&state, &tenant, channel, &member, 44100).await, 2);
    assert_eq!(notices(&state, &tenant, channel, &owner, 44100).await, 1);
    assert_eq!(
        system_notices(&state, &tenant, channel, "member_removed").await,
        1
    );
    assert_eq!(notices(&state, &tenant, channel, &dropped, 44101).await, 1);
    assert_eq!(notices(&state, &tenant, channel, &member, 44101).await, 0);
    let admins =
        super::group_state_postgres_tests::group_state_tags(&state, &tenant, channel, 39001).await;
    let mut admin_keys: Vec<&str> = admins
        .iter()
        .filter(|tag| tag[0] == "p")
        .map(|tag| tag[1].as_str())
        .collect();
    admin_keys.sort();
    let mut expected = vec![owner.as_str(), member.as_str()];
    expected.sort();
    assert_eq!(admin_keys, expected, "kind:39001 follows the newer list");
    assert_eq!(count_events(&state, &tenant, channel, 39002).await, 1);
}

/// An authority group follows the authority's list as published: an agent
/// (a key whose owner the relay recorded) and the `bot` role are applied,
/// whatever a group would refuse in an ordinary add. The relay's people-only
/// check applies to relay-managed adds, not to the list. The group's creator
/// is no owner, and the roster is the list's alone.
/// Mutation: refuse a group list that names a `bot` row, or one that names a
/// key with a recorded agent owner, in `accept_list` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_authority_group_applies_the_list_as_published_agents_and_bots_included() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-group-agents").await;
    let sealed = sealed_of(&state, &tenant, "group", "open").await;
    let (person, agent) = super::groups_postgres_tests::person_and_agent(&state, &tenant).await;
    let bot = Keys::generate();
    let (person_hex, agent_hex, bot_hex) = (
        person.public_key().to_hex(),
        agent.public_key().to_hex(),
        bot.public_key().to_hex(),
    );
    // The creator is no owner of an authority group, and there are no rows
    // before the first list.
    assert_eq!(roster(&state, &tenant, sealed.channel).await, vec![]);
    let group_list = |at, members: &[(&str, &str)]| {
        list_signed(&tenant, &sealed, &sealed.authority, at, members, |tags| {
            for tag in tags.iter_mut().filter(|tag| tag[0] == "t") {
                tag[1] = "group".into();
            }
        })
    };
    publish(
        &state,
        &tenant,
        &sealed.authority,
        group_list(
            now() - 100,
            &[
                (&person_hex, "owner"),
                (&agent_hex, "member"),
                (&bot_hex, "bot"),
            ],
        ),
    )
    .await
    .expect("a list naming an agent and a bot is accepted");
    let mut expected = vec![
        (person_hex.clone(), "owner".to_owned()),
        (agent_hex.clone(), "member".to_owned()),
        (bot_hex.clone(), "bot".to_owned()),
    ];
    expected.sort();
    assert_eq!(roster(&state, &tenant, sealed.channel).await, expected);

    // An agent at another role, and a later list that moves the bot to admin,
    // are applied the same way.
    publish(
        &state,
        &tenant,
        &sealed.authority,
        group_list(
            now() - 50,
            &[
                (&person_hex, "owner"),
                (&agent_hex, "admin"),
                (&bot_hex, "member"),
            ],
        ),
    )
    .await
    .expect("a second list");
    let mut expected = vec![
        (person_hex, "owner".to_owned()),
        (agent_hex, "admin".to_owned()),
        (bot_hex, "member".to_owned()),
    ];
    expected.sort();
    assert_eq!(roster(&state, &tenant, sealed.channel).await, expected);
}

/// A group keeps no joined or removed system messages (its history is the
/// events that manage it) but still gets the kind:44100 and kind:44101
/// notices, as a kind:9000 would give.
/// Mutation: drop the `group` argument of `emit_member_notice` in
/// `announce_authority_list` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_gets_the_notifications_but_no_system_messages() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-group").await;
    let sealed = sealed_of(&state, &tenant, "group", "open").await;
    let (owner, member) = (key(), key());
    let t = now();
    let group_list = |at, members: &[(&str, &str)]| {
        list_signed(&tenant, &sealed, &sealed.authority, at, members, |tags| {
            for tag in tags.iter_mut().filter(|tag| tag[0] == "t") {
                tag[1] = "group".into();
            }
        })
    };
    publish(
        &state,
        &tenant,
        &sealed.authority,
        group_list(t - 100, &[(&owner, "owner"), (&member, "member")]),
    )
    .await
    .expect("group list");
    publish(
        &state,
        &tenant,
        &sealed.authority,
        group_list(t - 50, &[(&owner, "owner")]),
    )
    .await
    .expect("removal");
    let channel = sealed.channel;
    assert_eq!(notices(&state, &tenant, channel, &member, 44100).await, 1);
    assert_eq!(notices(&state, &tenant, channel, &member, 44101).await, 1);
    assert_eq!(
        system_notices(&state, &tenant, channel, "member_joined").await,
        0
    );
    assert_eq!(
        system_notices(&state, &tenant, channel, "member_removed").await,
        0
    );
}
