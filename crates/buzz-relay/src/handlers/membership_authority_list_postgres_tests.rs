//! Postgres-backed tests for the authority's member list (NIP-MA) through the
//! real ingest path: accepting it, applying it, and everything the relay then
//! says and enforces about the channel's membership.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use uuid::Uuid;

use super::authority_metadata_postgres_tests::{count, http_read, live_reader};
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
    // Not `EventBuilder`, which drops a `p` tag naming the signer: the
    // authority may name itself.
    nostr::UnsignedEvent::new(
        signer.public_key(),
        Timestamp::from(at),
        Kind::Custom(39002),
        tags.into_iter().map(|tag| Tag::parse(tag).expect("tag")),
        "",
    )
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
    publish_message(state, tenant, signer, event)
        .await
        .map(|_| ())
}

/// [`publish`], with the relay's OK message when the event is accepted.
pub(super) async fn publish_message(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    signer: &Keys,
    event: Event,
) -> Result<String, String> {
    match ingest_event(state, tenant, event, http_auth(signer)).await {
        Ok(result) if result.accepted => Ok(result.message),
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
    // The same list again (a retry after a lost OK) is confirmed as a
    // duplicate and fires nothing: no notice, no re-signed discovery event.
    assert_eq!(
        publish_message(&state, &tenant, &sealed.authority, renewal.clone())
            .await
            .as_deref(),
        Ok("duplicate:"),
        "a resend of the current list is a duplicate, not invalid"
    );
    assert_eq!(
        system_notices(&state, &tenant, channel, "member_joined").await,
        4
    );
    assert_eq!(notices(&state, &tenant, channel, &member, 44100).await, 1);
    assert_eq!(live_ids().await, discovery_before, "and re-signs nothing");
    // A different list at the same second with a higher id is not the head.
    let same_second = renewal.created_at.as_secs();
    let rival = (0..)
        .map(|n| {
            list(
                &tenant,
                &sealed,
                same_second,
                &[
                    (&owner, "owner"),
                    (&admin, "admin"),
                    (&member, "member"),
                    (&dropped, "member"),
                    (&key(), if n % 2 == 0 { "member" } else { "admin" }),
                ],
            )
        })
        .find(|candidate| candidate.id.as_bytes() > renewal.id.as_bytes())
        .expect("a rival with a higher id");
    assert!(publish_message(&state, &tenant, &sealed.authority, rival)
        .await
        .expect_err("a different list at the head's second is not newer")
        .contains("not newer"),);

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

/// One REQ as `reader`: the IDs of the kind:39002 events it is served for
/// `filter` (a `#d` or `#p` entry added to `{"kinds":[39002]}`).
async fn list_ids(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    tag: &str,
    value: &str,
) -> Vec<String> {
    super::group_state_postgres_tests::req_event_ids(
        state,
        tenant,
        reader,
        serde_json::json!({"kinds": [39002], tag: [value]}),
    )
    .await
}

/// The discovery reads (`#d` and `#p`) that find every other channel's member
/// list find an authority channel's too, and in a private channel exactly the
/// spec's readers are served it ("Who can read the list"): its members and the
/// authority (who is not a member), and a key the current list removed from the
/// one before it. Not served: an outsider, a `writer` (current, or removed
/// while one), and a key that an earlier list removed. A renewal makes the
/// previous list's removals old, and a list that names a key again makes it a
/// member.
/// Mutation: drop `authority_lists` in `filter_to_query_params` → RED
/// (nobody gets the list); drop the `#d` arm in `push_pubkey_filter` → RED;
/// drop the authority arm, the removed arm, its `removed_by_event` match or
/// its writer exclusion in `Db::member_list_channels` → the matching reader
/// goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn discovery_reads_serve_the_authority_list_to_exactly_its_readers() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-discovery").await;
    let sealed = sealed(&state, &tenant).await;
    let [owner, member, writer, early, leaver, writer_leaver, outsider] =
        std::array::from_fn(|_| Keys::generate());
    let hex = |k: &Keys| k.public_key().to_hex();
    let t = now();
    let named = |people: &[(&Keys, &str)]| -> Vec<(String, String)> {
        people
            .iter()
            .map(|(k, role)| (hex(k), (*role).to_string()))
            .collect()
    };
    let publish_list = |at: i64, people: Vec<(String, String)>| {
        let event = list(
            &tenant,
            &sealed,
            (t as i64 + at) as u64,
            &people
                .iter()
                .map(|(k, r)| (k.as_str(), r.as_str()))
                .collect::<Vec<_>>(),
        );
        let (state, tenant, authority) = (&state, &tenant, &sealed.authority);
        async move {
            publish(state, tenant, authority, event.clone())
                .await
                .expect("list accepted");
            event
        }
    };
    let channel = sealed.channel.to_string();
    let served = |event: &Event| vec![event.id.to_hex()];
    let nothing: Vec<String> = Vec::new();
    let by_d = |who: &Keys| {
        let (state, tenant, channel) = (&state, &tenant, channel.clone());
        let who = who.clone();
        async move { list_ids(state, tenant, &who, "#d", &channel).await }
    };
    let by_author = |who: &Keys| {
        let (state, tenant) = (&state, &tenant);
        let who = who.clone();
        async move {
            super::group_state_postgres_tests::req_event_ids(
                state,
                tenant,
                &who,
                serde_json::json!({"kinds": [39002], "authors": [who.public_key().to_hex()]}),
            )
            .await
        }
    };

    // List 1 names everyone but the outsider.
    let first = publish_list(
        -100,
        named(&[
            (&owner, "owner"),
            (&member, "member"),
            (&writer, "writer"),
            (&early, "member"),
            (&leaver, "member"),
            (&writer_leaver, "writer"),
        ]),
    )
    .await;
    for (who, label) in [(&member, "member"), (&owner, "owner"), (&early, "member")] {
        for (tag, value) in [("#d", channel.clone()), ("#p", hex(&member))] {
            assert_eq!(
                list_ids(&state, &tenant, who, tag, &value).await,
                served(&first),
                "{label} reads {tag}"
            );
        }
    }
    assert_eq!(
        by_d(&sealed.authority).await,
        served(&first),
        "the authority, who is no member, reads it by d"
    );
    assert_eq!(
        by_author(&sealed.authority).await,
        served(&first),
        "and by its own key"
    );
    for (who, label) in [(&outsider, "outsider"), (&writer, "current writer")] {
        for (tag, value) in [("#d", channel.clone()), ("#p", hex(&member))] {
            assert_eq!(
                list_ids(&state, &tenant, who, tag, &value).await,
                nothing,
                "{label} reads {tag}"
            );
        }
    }

    // List 2 removes `early`, who then reads the list that removed it.
    let keep = |extra: &[(&Keys, &str)]| {
        let mut people = named(&[(&owner, "owner"), (&member, "member"), (&writer, "writer")]);
        people.extend(named(extra));
        people
    };
    let second = publish_list(
        -60,
        keep(&[(&leaver, "member"), (&writer_leaver, "writer")]),
    )
    .await;
    assert_eq!(by_d(&early).await, served(&second), "removed by this list");
    assert_eq!(by_d(&leaver).await, served(&second), "still a member");
    assert_eq!(by_d(&outsider).await, nothing);

    // List 3 removes `leaver` and the writer. `early` was removed two lists
    // ago, and a key removed while a writer never reads.
    let third = publish_list(-30, keep(&[])).await;
    assert_eq!(by_d(&leaver).await, served(&third), "removed by this list");
    assert_eq!(
        by_d(&writer_leaver).await,
        nothing,
        "removed while a writer"
    );
    assert_eq!(
        by_d(&early).await,
        nothing,
        "an earlier list removed it, not this one"
    );
    assert_eq!(by_d(&writer).await, nothing, "a current writer");
    assert_eq!(by_d(&member).await, served(&third), "only the current list");
    assert_eq!(by_d(&sealed.authority).await, served(&third));

    // A renewal replaces the list: nobody it left out is a reader any more.
    let renewal = publish_list(-20, keep(&[])).await;
    assert_eq!(by_d(&leaver).await, nothing, "removed by an older list now");
    assert_eq!(by_d(&member).await, served(&renewal));
    assert_eq!(by_d(&sealed.authority).await, served(&renewal));

    // Naming it again makes it a member, who reads the list.
    let fifth = publish_list(-10, keep(&[(&leaver, "member")])).await;
    assert_eq!(by_d(&leaver).await, served(&fifth), "named again");
}

/// The HTTP bridge is no narrower than REQ for the authority's list: over
/// `/query` and `/count` the authority (not a member) and the key the current
/// list removed read it; an outsider, a current writer, a key removed while a
/// writer and a key an earlier list removed do not; and the removed key reads
/// none of the channel's messages.
/// Mutations: drop the 39002 pass-through at the bridge's post-filter → the
/// authority and the removed key read nothing → RED; admit every kind in the
/// SQL arm → `/count` counts the channel's messages → RED, and with the
/// pass-through also letting every kind by, `/query` returns them too → RED
/// (the kind test there is the second line of defence behind the SQL).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_http_bridge_serves_the_authority_list_to_exactly_its_readers() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-http").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, leaver, earlier, writer, ex_writer, outsider) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let hex = |k: &Keys| k.public_key().to_hex();
    let t = now();
    let publish_list = |at: u64, members: Vec<(String, &'static str)>| {
        let (state, tenant, sealed) = (&state, &tenant, &sealed);
        async move {
            let members: Vec<(&str, &str)> =
                members.iter().map(|(k, r)| (k.as_str(), *r)).collect();
            let event = list(tenant, sealed, at, &members);
            publish(state, tenant, &sealed.authority, event.clone())
                .await
                .expect("list accepted");
            event
        }
    };
    publish_list(
        t - 300,
        vec![
            (hex(&owner), "owner"),
            (hex(&leaver), "member"),
            (hex(&earlier), "member"),
            (hex(&writer), "writer"),
            (hex(&ex_writer), "writer"),
        ],
    )
    .await;
    publish_list(
        t - 200,
        vec![
            (hex(&owner), "owner"),
            (hex(&leaver), "member"),
            (hex(&writer), "writer"),
            (hex(&ex_writer), "writer"),
        ],
    )
    .await;
    post(&state, &tenant, &leaver, sealed.channel, "while a member")
        .await
        .expect("the member posts");
    let current = publish_list(
        t - 100,
        vec![(hex(&owner), "owner"), (hex(&writer), "writer")],
    )
    .await;

    let channel = sealed.channel.to_string();
    let list_filter = serde_json::json!({"kinds": [39002], "#d": [channel]});
    let current_id = vec![current.id.to_hex()];
    for (who, label, readable) in [
        (&sealed.authority, "the authority, not a member", true),
        (&leaver, "a key the current list removed", true),
        (&owner, "a member", true),
        (&outsider, "an outsider", false),
        (&writer, "a current writer", false),
        (&ex_writer, "a key removed while a writer", false),
        (&earlier, "a key an earlier list removed", false),
    ] {
        let (ids, counted) = http_read(&state, &tenant, who, list_filter.clone()).await;
        let (expected, expected_count) = if readable {
            (current_id.clone(), 1)
        } else {
            (vec![], 0)
        };
        assert_eq!(ids, expected, "{label} over /query");
        assert_eq!(counted, expected_count, "{label} over /count");
    }

    // Nothing else of the channel comes with the list.
    let mixed = serde_json::json!({"kinds": [9, 39000, 39001, 39002], "#d": [channel]});
    assert_eq!(
        http_read(&state, &tenant, &leaver, mixed).await,
        (current_id.clone(), 1),
        "the removed key reads the list and not the channel's metadata"
    );
    let messages = serde_json::json!({"kinds": [9], "#h": [channel]});
    assert_eq!(
        http_read(&state, &tenant, &leaver, messages).await,
        (vec![], 0),
        "the removed key reads no message of the channel"
    );
    let own = serde_json::json!({"kinds": [9, 39002], "authors": [hex(&leaver)]});
    assert_eq!(
        http_read(&state, &tenant, &leaver, own).await,
        (vec![], 0),
        "nor its own messages from before it was removed"
    );
    // The member still reads the channel's messages.
    let (ids, _) = http_read(
        &state,
        &tenant,
        &owner,
        serde_json::json!({"kinds": [9], "#h": [channel]}),
    )
    .await;
    assert_eq!(
        ids.len(),
        1,
        "the member reads the channel's message: {ids:?}"
    );
}

/// A key the list removed reads that list and nothing else of the channel: a
/// read that asks for the channel's metadata and roster as well gets only the
/// list, a plain list read does not return another channel's list, and the
/// channel's messages stay unread.
/// Mutation: let the removed-key arm admit every kind → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_key_the_list_removed_reads_the_list_and_nothing_else() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-only").await;
    let sealed = sealed(&state, &tenant).await;
    let other = sealed_of(&state, &tenant, "stream", "private").await;
    let (owner, leaver) = (Keys::generate(), Keys::generate());
    let hex = |k: &Keys| k.public_key().to_hex();
    let t = now();
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 100,
            &[
                (&hex(&owner), "owner"),
                (&hex(&leaver), "member"),
                (&hex(&sealed.authority), "member"),
            ],
        ),
    )
    .await
    .expect("first");
    post(&state, &tenant, &leaver, sealed.channel, "a message")
        .await
        .expect("posts while a member");
    post(
        &state,
        &tenant,
        &sealed.authority,
        sealed.channel,
        "authority",
    )
    .await
    .expect("the authority posts while it is a member");
    publish(
        &state,
        &tenant,
        &other.authority,
        list(&tenant, &other, t - 100, &[(&hex(&owner), "owner")]),
    )
    .await
    .expect("other channel list");
    let second = list(&tenant, &sealed, t - 50, &[(&hex(&owner), "owner")]);
    publish(&state, &tenant, &sealed.authority, second.clone())
        .await
        .expect("removal");

    let channel = sealed.channel.to_string();
    let read = |filter: serde_json::Value| {
        let (state, tenant, leaver) = (&state, &tenant, &leaver);
        async move {
            super::group_state_postgres_tests::req_event_ids(state, tenant, leaver, filter).await
        }
    };
    assert_eq!(
        read(serde_json::json!({"kinds": [39000, 39001, 39002], "#d": [channel]})).await,
        vec![second.id.to_hex()],
        "the removed key reads the list and not the channel's metadata"
    );
    assert_eq!(
        read(serde_json::json!({"kinds": [39002]})).await,
        vec![second.id.to_hex()],
        "a plain list read returns this list only, not the other channel's"
    );
    // COUNT follows the same rule as the read.
    for (who, label, expected) in [
        (&leaver, "the removed key", 1),
        (&sealed.authority, "the authority", 1),
        (&owner, "a member", 1),
    ] {
        assert_eq!(
            count(
                &state,
                &tenant,
                who,
                serde_json::json!({"kinds": [39002], "#d": [channel]})
            )
            .await,
            expected,
            "{label} counts the list"
        );
    }
    assert_eq!(
        count(
            &state,
            &tenant,
            &sealed.authority,
            serde_json::json!({"kinds": [9, 39002], "authors": [hex(&sealed.authority)]}),
        )
        .await,
        1,
        "and counts none of the messages it posted while a member"
    );
    assert_eq!(
        count(
            &state,
            &tenant,
            &Keys::generate(),
            serde_json::json!({"kinds": [39002], "#d": [channel]}),
        )
        .await,
        0,
        "an outsider counts nothing"
    );
    // The authority, no longer a member, reads its list and none of the
    // messages it posted while it was one.
    assert_eq!(
        super::group_state_postgres_tests::req_event_ids(
            &state,
            &tenant,
            &sealed.authority,
            serde_json::json!({"kinds": [9, 39002], "authors": [hex(&sealed.authority)]}),
        )
        .await,
        vec![second.id.to_hex()],
        "the authority's own messages stay with the channel"
    );
    let (conn, mut frames) = super::group_state_postgres_tests::test_conn(&tenant, &leaver);
    let message_filter: nostr::Filter =
        serde_json::from_value(serde_json::json!({"kinds": [9], "#h": [channel]})).expect("filter");
    crate::handlers::req::handle_req(
        "m".into(),
        vec![message_filter],
        vec![None],
        conn,
        state.clone(),
    )
    .await;
    let frame = frames.try_recv().expect("a frame");
    let axum::extract::ws::Message::Text(text) = frame else {
        panic!("text frame");
    };
    assert!(
        text.contains("CLOSED") && text.contains("not a channel member"),
        "the channel's messages stay closed to it: {text}"
    );
}

/// In an open authority channel anyone in the community reads the list, and
/// a `#d` read naming several channels returns each channel's own signer's
/// list (an authority channel's by its authority, an ordinary channel's by
/// the relay) without leaking one channel's list through another's `d`.
/// Mutation: make the `#d` arm of `push_pubkey_filter` match the relay key
/// only → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_open_authority_channels_list_is_public_and_multi_d_reads_mix_signers() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-open").await;
    let open = sealed_of(&state, &tenant, "stream", "open").await;
    let other = sealed(&state, &tenant).await;
    let ordinary_creator = Keys::generate();
    let ordinary =
        super::group_state_postgres_tests::create_channel(&state, &tenant, &ordinary_creator, &[])
            .await;
    let t = now();
    let open_list = list(&tenant, &open, t - 100, &[(&key(), "owner")]);
    publish(&state, &tenant, &open.authority, open_list.clone())
        .await
        .expect("open list");
    let other_list = list(&tenant, &other, t - 100, &[(&key(), "owner")]);
    publish(&state, &tenant, &other.authority, other_list.clone())
        .await
        .expect("private list");

    let outsider = Keys::generate();
    assert_eq!(
        list_ids(&state, &tenant, &outsider, "#d", &open.channel.to_string()).await,
        vec![open_list.id.to_hex()],
        "anyone reads an open channel's list"
    );
    assert!(
        list_ids(&state, &tenant, &outsider, "#d", &other.channel.to_string())
            .await
            .is_empty(),
        "a private channel's list stays private"
    );
    let ordinary_ids = super::group_state_postgres_tests::req_event_ids(
        &state,
        &tenant,
        &outsider,
        serde_json::json!({"kinds": [39002], "#d": [
            open.channel.to_string(),
            ordinary.to_string(),
            "not-a-channel",
        ]}),
    )
    .await;
    assert_eq!(
        ordinary_ids.len(),
        2,
        "the open list and the relay's own: {ordinary_ids:?}"
    );
    assert!(ordinary_ids.contains(&open_list.id.to_hex()));
}

/// Deleting the channel (kind:9008) by the owner the list named stops the
/// relay serving the authority's list: it is soft-deleted with the
/// channel's other discovery events, to members' reads and to the database
/// alike, and the authority can no longer publish one for the channel.
/// Mutation: drop the authority-signed arm of `soft_delete_discovery_events`
/// → RED (the list stays live and is still served).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_the_channel_stops_serving_the_authority_list() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-delete").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, member) = (Keys::generate(), Keys::generate());
    let t = now();
    let current = list(
        &tenant,
        &sealed,
        t - 100,
        &[
            (&owner.public_key().to_hex(), "owner"),
            (&member.public_key().to_hex(), "member"),
        ],
    );
    publish(&state, &tenant, &sealed.authority, current.clone())
        .await
        .expect("list");
    let channel = sealed.channel.to_string();
    assert_eq!(
        list_ids(&state, &tenant, &member, "#d", &channel).await,
        vec![current.id.to_hex()]
    );

    let delete = EventBuilder::new(Kind::Custom(9008), "")
        .tags([Tag::parse(["h", &channel]).expect("h tag")])
        .sign_with_keys(&owner)
        .expect("sign delete");
    publish(&state, &tenant, &owner, delete)
        .await
        .expect("the owner deletes the channel");

    assert!(
        lists_of(&state, &tenant, sealed.channel).await.is_empty(),
        "the list is soft-deleted with the channel"
    );
    assert!(list_ids(&state, &tenant, &member, "#d", &channel)
        .await
        .is_empty());
    refused_with(
        publish(
            &state,
            &tenant,
            &sealed.authority,
            list(
                &tenant,
                &sealed,
                t - 50,
                &[(&owner.public_key().to_hex(), "owner")],
            ),
        )
        .await,
        "restricted",
    );
}

/// What a live connection was sent since the last read: each frame's verb and,
/// for an EVENT, its id.
pub(super) async fn live_frames(
    frames: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) -> Vec<(String, String)> {
    // The list is fanned out before the call that published it returns, but
    // a CLOSED can follow it; give both a moment to be queued.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut seen = Vec::new();
    while let Ok(frame) = frames.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("relay frame");
        let verb = message[0].as_str().unwrap_or_default().to_owned();
        let id = if verb == "EVENT" {
            message[2]["id"].as_str().unwrap_or_default().to_owned()
        } else {
            message[2].as_str().unwrap_or_default().to_owned()
        };
        seen.push((verb, id));
    }
    seen
}

/// An authority its own list names a `writer` does not read that list, and
/// neither does one the current list removed while it was a writer: not by
/// `#d` or its own key over REQ, not over `/query` or `/count`, and not live.
/// Named at any other role, or not named, it reads it. A writer removal that
/// an earlier list made does not count after a newer list.
/// Mutation: drop the writer exclusion from the authority arm of
/// `member_list_channels`, or from `authority_may_read_member_list` (the live
/// gate) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_authority_its_own_list_names_a_writer_does_not_read_it() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-self-writer").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, member) = (Keys::generate(), Keys::generate());
    let hex = |k: &Keys| k.public_key().to_hex();
    let (me, t) = (hex(&sealed.authority), now());
    let channel = sealed.channel.to_string();
    let publish_list = |at: i64, members: Vec<(String, &'static str)>| {
        let (state, tenant, sealed) = (&state, &tenant, &sealed);
        async move {
            let members: Vec<(&str, &str)> =
                members.iter().map(|(k, r)| (k.as_str(), *r)).collect();
            let event = list(tenant, sealed, t.saturating_add_signed(at), &members);
            publish(state, tenant, &sealed.authority, event.clone())
                .await
                .expect("list accepted");
            event
        }
    };
    // Every read of the list by the authority: REQ by `#d` and by author,
    // `/query`, `/count`.
    let reads = |expected: Vec<String>, label: &'static str| {
        let (state, tenant, sealed, channel) = (&state, &tenant, &sealed, channel.clone());
        async move {
            let by_d = list_ids(state, tenant, &sealed.authority, "#d", &channel).await;
            let by_author = super::group_state_postgres_tests::req_event_ids(
                state,
                tenant,
                &sealed.authority,
                serde_json::json!({"kinds": [39002], "authors": [sealed.authority.public_key().to_hex()]}),
            )
            .await;
            let filter = serde_json::json!({"kinds": [39002], "#d": [channel]});
            let (over_http, counted) = http_read(state, tenant, &sealed.authority, filter).await;
            assert_eq!(by_d, expected, "{label}: by d");
            assert_eq!(by_author, expected, "{label}: by its own key");
            assert_eq!(over_http, expected, "{label}: over /query");
            assert_eq!(counted, expected.len() as u64, "{label}: over /count");
        }
    };

    // Named a member: a member reads the list like any.
    let first = publish_list(
        -100,
        vec![
            (hex(&owner), "owner"),
            (hex(&member), "member"),
            (me.clone(), "member"),
        ],
    )
    .await;
    reads(vec![first.id.to_hex()], "named a member").await;

    // Subscribed live as a member, then named a writer: the list that does it
    // is not sent to the authority.
    let filter = serde_json::json!({"kinds": [39002], "#d": [channel]});
    let mut live = live_reader(&state, &tenant, &sealed.authority, filter).await;
    let second = publish_list(
        -80,
        vec![
            (hex(&owner), "owner"),
            (hex(&member), "member"),
            (me.clone(), "writer"),
        ],
    )
    .await;
    reads(vec![], "named a writer").await;
    assert!(
        live_frames(&mut live).await.is_empty(),
        "the list that names the authority a writer is not sent to it"
    );
    let _ = second;

    // Removed while a writer by the current list.
    publish_list(-60, vec![(hex(&owner), "owner"), (hex(&member), "member")]).await;
    reads(vec![], "removed while a writer").await;

    // A renewal that does not name it: that removal is now an earlier list's.
    let renewal = publish_list(-40, vec![(hex(&owner), "owner"), (hex(&member), "member")]).await;
    reads(vec![renewal.id.to_hex()], "not named, after a renewal").await;

    // Named a guest: reads it.
    let guest = publish_list(-20, vec![(hex(&owner), "owner"), (me.clone(), "guest")]).await;
    reads(vec![guest.id.to_hex()], "named a guest").await;
}

/// Back-to-back lists run their live effects concurrently, so the first
/// list's can land after the second has put a key back. A key the first list
/// removed (or demoted to writer) and the second added (or promoted) again,
/// which then opened a subscription, keeps it: the late eviction finds the
/// key no longer in the state the first list put it in. The late effects are
/// run by hand after the second list commits, which is the interleaving.
/// Mutation: evict without reading the key's current standing
/// (`fenced_standing_effects` skipping its `still_removed` test) → both
/// subscriptions lose the channel and the next list does not reach them → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_late_eviction_leaves_a_key_a_later_list_put_back() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-late-effects").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, removed, demoted) = (Keys::generate(), Keys::generate(), Keys::generate());
    let hex = |k: &Keys| k.public_key().to_hex();
    let t = now();
    let channel = sealed.channel;
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 100,
            &[
                (&hex(&owner), "owner"),
                (&hex(&removed), "member"),
                (&hex(&demoted), "member"),
            ],
        ),
    )
    .await
    .expect("first list");

    // List 1 removes one key and demotes the other, and commits. Its live
    // effects have not run yet.
    let one = list(
        &tenant,
        &sealed,
        t - 80,
        &[(&hex(&owner), "owner"), (&hex(&demoted), "writer")],
    );
    let write = state
        .db
        .apply_authority_list(
            buzz_db::Scope::Channel(tenant.community(), channel),
            &one,
            now(),
            buzz_db::membership_authority::AuthorityListPolicy {
                relay_keys: &state.relay_keypair,
                allow_upgrade: false,
                allow_handoff: false,
                mentionable_groups: false,
            },
        )
        .await
        .expect("list one commits");
    let buzz_db::membership_authority::AuthorityListWrite::Applied(applied) = write else {
        panic!("list one is applied");
    };
    // List 2 puts both back, through the relay, and runs its effects.
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 60,
            &[
                (&hex(&owner), "owner"),
                (&hex(&removed), "member"),
                (&hex(&demoted), "member"),
            ],
        ),
    )
    .await
    .expect("second list");
    // Both open a subscription after list 2.
    let filter = serde_json::json!({"kinds": [39002], "#d": [channel.to_string()]});
    let mut removed_rx = live_reader(&state, &tenant, &removed, filter.clone()).await;
    let mut demoted_rx = live_reader(&state, &tenant, &demoted, filter).await;

    // List 1's effects now land.
    super::side_effects::announce_authority_list(
        &tenant,
        &state,
        channel,
        &sealed.authority.public_key().to_bytes(),
        &applied.channel_type,
        &applied.changes,
    )
    .await;

    let third = list(
        &tenant,
        &sealed,
        t - 40,
        &[
            (&hex(&owner), "owner"),
            (&hex(&removed), "member"),
            (&hex(&demoted), "member"),
        ],
    );
    publish(&state, &tenant, &sealed.authority, third.clone())
        .await
        .expect("third list");
    for (rx, who) in [
        (&mut removed_rx, "the key list 1 removed"),
        (&mut demoted_rx, "the key list 1 demoted"),
    ] {
        assert_eq!(
            live_frames(rx).await,
            vec![("EVENT".to_string(), third.id.to_hex())],
            "{who} keeps its subscription and is sent the next list"
        );
    }
}

/// Live delivery follows the read rule: when a list removes someone who holds
/// a live list subscription, that key is sent the list that removed it, and
/// no list after it; a member it keeps is sent it too, and a connection that
/// reads nothing of the channel is sent nothing.
/// Mutation: drop the removed-key arm of the fan-out gate
/// (`member_list_readers`) → RED; fan the list out without awaiting it before
/// the eviction in `accept_list` → RED (the subscription has lost the channel
/// before the list reaches it).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_that_removes_a_subscriber_is_delivered_to_it_before_it_is_closed() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-live").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, member, leaver, outsider) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let hex = |k: &Keys| k.public_key().to_hex();
    let t = now();
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 100,
            &[
                (&hex(&owner), "owner"),
                (&hex(&member), "member"),
                (&hex(&leaver), "member"),
            ],
        ),
    )
    .await
    .expect("first list");
    let filter = serde_json::json!({"kinds": [39002], "#d": [sealed.channel.to_string()]});
    let mut leaver_rx = live_reader(&state, &tenant, &leaver, filter.clone()).await;
    let mut member_rx = live_reader(&state, &tenant, &member, filter.clone()).await;
    let mut outsider_rx = live_reader(&state, &tenant, &outsider, filter).await;

    let second = list(
        &tenant,
        &sealed,
        t - 50,
        &[(&hex(&owner), "owner"), (&hex(&member), "member")],
    );
    publish(&state, &tenant, &sealed.authority, second.clone())
        .await
        .expect("removal");

    let id = second.id.to_hex();
    assert_eq!(
        live_frames(&mut leaver_rx).await,
        vec![("EVENT".to_string(), id.clone())],
        "the removed key is sent the list that removed it"
    );
    assert_eq!(
        live_frames(&mut member_rx).await,
        vec![("EVENT".to_string(), id)],
        "a member the list keeps is sent it"
    );
    assert!(
        live_frames(&mut outsider_rx).await.is_empty(),
        "a connection that reads nothing of the channel is sent nothing"
    );

    // Its channel access is gone after that one list: the next list, a
    // renewal, does not reach it, and does reach the member.
    let third = list(
        &tenant,
        &sealed,
        t - 20,
        &[(&hex(&owner), "owner"), (&hex(&member), "member")],
    );
    publish(&state, &tenant, &sealed.authority, third.clone())
        .await
        .expect("renewal");
    assert!(
        live_frames(&mut leaver_rx).await.is_empty(),
        "a later list is not sent to a key an earlier one removed"
    );
    assert_eq!(
        live_frames(&mut member_rx).await,
        vec![("EVENT".to_string(), third.id.to_hex())]
    );
}

/// A private authority channel's creator reads its kind:39000 only until the
/// authority's first list is accepted (NIP-MA); the authority always does. A
/// first list that names the creator as a member leaves it reading as a
/// member, and one that names it a writer does not: a writer reads nothing of
/// the channel.
/// Mutation: drop the list test from the creator branch of
/// `GROUP_METADATA_CHANNELS_SQL` (or from the per-channel check) → the
/// stranger and the unnamed creator keep reading → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_creator_stops_reading_the_metadata_after_the_first_list() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-creator-metadata").await;
    let t = now();
    let reads = |reader: &Keys, channel: Uuid| {
        let (state, tenant, reader) = (state.clone(), tenant.clone(), reader.clone());
        async move {
            !super::group_state_postgres_tests::req_event_ids(
                &state,
                &tenant,
                &reader,
                serde_json::json!({"kinds": [39000], "#d": [channel.to_string()]}),
            )
            .await
            .is_empty()
        }
    };
    let owner = key();
    for (case, creator_role, creator_reads_after) in [
        ("not named", None, false),
        ("named a member", Some("member"), true),
        ("named a writer", Some("writer"), false),
    ] {
        let sealed = sealed(&state, &tenant).await;
        let creator_hex = sealed.creator.public_key().to_hex();
        assert!(
            reads(&sealed.creator, sealed.channel).await,
            "{case}: before"
        );
        assert!(
            reads(&sealed.authority, sealed.channel).await,
            "{case}: before"
        );

        let mut members = vec![(owner.as_str(), "owner")];
        if let Some(role) = creator_role {
            members.push((creator_hex.as_str(), role));
        }
        publish(
            &state,
            &tenant,
            &sealed.authority,
            list(&tenant, &sealed, t - 100, &members),
        )
        .await
        .unwrap_or_else(|error| panic!("{case}: {error}"));

        assert_eq!(
            reads(&sealed.creator, sealed.channel).await,
            creator_reads_after,
            "{case}: after the first list"
        );
        assert!(
            reads(&sealed.authority, sealed.channel).await,
            "{case}: the authority always reads it"
        );
    }
}

/// The authority, who is not a member, holds a live subscription on its
/// channel's member list and is sent each list as it is accepted, and an
/// outsider's subscription on the same filter is sent none.
/// Mutation: drop the authority arm of the fan-out gate
/// (`member_list_readers`), or the channels a kind:39002 filter names from
/// the live scope (`filter_live_scope`) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_authority_receives_its_channels_lists_live_without_being_a_member() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-live-authority").await;
    let sealed = sealed(&state, &tenant).await;
    let outsider = Keys::generate();
    let filter = serde_json::json!({"kinds": [39002], "#d": [sealed.channel.to_string()]});
    let mut authority = live_reader(&state, &tenant, &sealed.authority, filter.clone()).await;
    let mut stranger = live_reader(&state, &tenant, &outsider, filter).await;

    let first = list(&tenant, &sealed, now() - 100, &[(&key(), "owner")]);
    publish(&state, &tenant, &sealed.authority, first.clone())
        .await
        .expect("publish");
    assert_eq!(
        live_frames(&mut authority).await,
        vec![("EVENT".to_owned(), first.id.to_hex())]
    );
    assert!(live_frames(&mut stranger).await.is_empty());
}
