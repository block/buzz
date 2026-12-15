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
    count_events, member_rows, refused_with, try_publish, with_flag,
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

pub(super) fn naming(next: &str) -> impl FnOnce(&mut Vec<Vec<String>>) + '_ {
    move |tags| tags.push(vec!["membership_authority".into(), next.into()])
}

/// An ordinary open channel whose creator (its owner) holds the key. The
/// `Sealed` is only a carrier for the list builders: its authority is the
/// creator until an upgrade names another key.
pub(super) async fn ordinary_of(state: &Arc<AppState>, tenant: &TenantContext) -> Sealed {
    let creator = Keys::generate();
    let channel =
        super::group_state_postgres_tests::create_channel(state, tenant, &creator, &[]).await;
    Sealed {
        authority: creator.clone(),
        creator,
        channel,
    }
}

/// An owner upgrades an ordinary channel through ingest: the list is accepted
/// whole, the membership is the list, kind:39000 names the new key, the relay's
/// own list is gone and the new key's lists are the channel's from then on.
/// The owner's next list is refused as any stranger's is.
/// Mutation: drop the upgrade branch of `list_channel`, or pass
/// `allow_upgrade: false` in `accept_list` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_owner_upgrades_a_channel_by_listing_an_authority() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-upgrade").await;
    let channel = ordinary_of(&state, &tenant).await;
    let (service, member) = (Keys::generate(), key());
    let (service_hex, owner) = (
        service.public_key().to_hex(),
        channel.creator.public_key().to_hex(),
    );
    // The relay's own list is dated now; the upgrade must be newer.
    let t = now() + 100;
    assert_eq!(
        count_events(&state, &tenant, channel.channel, 39002).await,
        1
    );

    let upgrade = list_signed(
        &tenant,
        &channel,
        &channel.creator,
        t,
        &[(&owner, "owner"), (&member, "member")],
        naming(&service_hex),
    );
    publish(&state, &tenant, &channel.creator, upgrade.clone())
        .await
        .expect("the owner's upgrade is accepted");

    let mut expected = vec![
        (owner.clone(), "owner".into()),
        (member.clone(), "member".into()),
    ];
    expected.sort();
    assert_eq!(roster(&state, &tenant, channel.channel).await, expected);
    let metadata = group_state_tags(&state, &tenant, channel.channel, 39000).await;
    assert!(
        metadata
            .iter()
            .any(|tag| tag[..] == ["membership_authority", service_hex.as_str()]),
        "kind:39000 names the authority: {metadata:?}"
    );
    assert_eq!(
        lists_of(&state, &tenant, channel.channel).await,
        vec![(owner.clone(), upgrade.id.as_bytes().to_vec())],
        "the owner's list is the only one served; the relay's is retired"
    );

    // The owner is no longer the channel's list signer.
    let later = list_signed(
        &tenant,
        &channel,
        &channel.creator,
        t + 10,
        &[(&owner, "owner")],
        |_| {},
    );
    refused_with(
        publish(&state, &tenant, &channel.creator, later).await,
        "restricted: relay-only kind",
    );
    let service_sealed = Sealed {
        authority: service.clone(),
        creator: channel.creator.clone(),
        channel: channel.channel,
    };
    publish(
        &state,
        &tenant,
        &service,
        list(&tenant, &service_sealed, t + 20, &[(&owner, "owner")]),
    )
    .await
    .expect("the new authority publishes");
    assert_eq!(roster(&state, &tenant, channel.channel).await.len(), 1);
}

/// A membership change whose roster re-sign failed, then an upgrade: the CLI
/// reads the channel's current kind:39002 from the writer (`consistency:
/// "strong"`) and builds the upgrade list from it. The relay compares its
/// roster with `channel_members` first, so no queued retry is needed (none is
/// left here): while the re-sign cannot be done the read fails rather than
/// answer the stale roster; once it can, it answers the roster re-signed from
/// the table, and the upgrade built from it leaves the removed key out, as it
/// stays out of the channel after the upgrade applies. `by_leave` makes the
/// change the member's own kind:9022, which removes through `Db::remove_member`
/// and queues no retry at all; otherwise it is the owner's kind:9001.
async fn an_upgrade_after_a_failed_re_sign_keeps_the_departed_key_out(by_leave: bool) {
    use super::membership_authority_effects_postgres_tests::{
        command, inject_roster_fault, lift_roster_fault, members_table, strong_roster,
    };
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "upgrade-after-failed-re-sign").await;
    let channel = ordinary_of(&state, &tenant).await;
    let (removed, service) = (Keys::generate(), Keys::generate());
    let removed_hex = removed.public_key().to_hex();
    let owner = channel.creator.public_key().to_hex();
    publish(
        &state,
        &tenant,
        &channel.creator,
        command(9000, channel.channel, &channel.creator, &removed),
    )
    .await
    .expect("the add");
    // No follow-up is left: the retries were used up, or never queued.
    sqlx::query("DELETE FROM outbox WHERE channel_id = $1 AND kind = $2")
        .bind(channel.channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("the add's item is done");
    inject_roster_fault(&state).await;
    let (signer, change) = if by_leave {
        let leave = EventBuilder::new(Kind::Custom(9022), "")
            .tags([Tag::parse(["h", &channel.channel.to_string()]).expect("h tag")])
            .sign_with_keys(&removed)
            .expect("sign");
        (&removed, leave)
    } else {
        (
            &channel.creator,
            command(9001, channel.channel, &channel.creator, &removed),
        )
    };
    publish(&state, &tenant, signer, change)
        .await
        .expect("the change commits though its roster could not be signed");
    if by_leave {
        sqlx::query("DELETE FROM outbox WHERE channel_id = $1 AND kind = $2")
            .bind(channel.channel)
            .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
            .execute(state.db.pool())
            .await
            .expect("none left");
    }
    assert!(!members_table(&state, &tenant, channel.channel)
        .await
        .contains(&removed_hex));

    // The base of the upgrade, as the CLI reads it.
    assert!(
        strong_roster(&state, &tenant, &channel.creator, channel.channel)
            .await
            .is_err(),
        "the stale roster is not served while the refresh cannot be done"
    );
    lift_roster_fault(&state).await;
    let base = strong_roster(&state, &tenant, &channel.creator, channel.channel)
        .await
        .expect("the strong read");
    assert!(
        !base.iter().any(|(key, _)| *key == removed_hex),
        "the base names the departed key: {base:?}"
    );

    let service_hex = service.public_key().to_hex();
    let members: Vec<(&str, &str)> = base
        .iter()
        .map(|(key, role)| (key.as_str(), role.as_str()))
        .collect();
    let upgrade = list_signed(
        &tenant,
        &channel,
        &channel.creator,
        now() + 100,
        &members,
        naming(&service_hex),
    );
    publish(&state, &tenant, &channel.creator, upgrade)
        .await
        .expect("the upgrade is accepted");
    assert_eq!(
        roster(&state, &tenant, channel.channel).await,
        vec![(owner, "owner".to_owned())],
        "the departed key stays out after the upgrade"
    );
}

/// An owner's removal (kind:9001) whose roster re-sign failed.
/// Mutation: skip the refresh in `refresh_stale_member_lists` → the strong
/// read returns the removed key and the upgrade restores it (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upgrade_built_from_a_strong_read_never_restores_a_removed_key() {
    an_upgrade_after_a_failed_re_sign_keeps_the_departed_key_out(false).await;
}

/// A member's own leave (kind:9022) whose roster re-sign failed: nothing
/// queued a retry, and the upgrade still does not restore the leaver.
/// Mutation: as above, or compare only a pending outbox item → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upgrade_built_from_a_strong_read_never_restores_a_key_that_left() {
    an_upgrade_after_a_failed_re_sign_keeps_the_departed_key_out(true).await;
}

/// An upgrade changes nobody's right to delete the channel: the upgrade list
/// names its owners, so only they can, as in any channel with a list, and the
/// creator, once the list demotes it, can't (NIP-MA lets a creator delete a
/// channel only until the authority's first list, and an upgraded channel never
/// needs it). The owner the list names can.
/// Mutation: drop the `NOT EXISTS` list test of
/// `creator_may_delete_authority_channel` → the demoted creator deletes → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upgraded_channels_creator_deletes_it_only_as_a_listed_owner() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-upgrade-delete").await;
    let channel = ordinary_of(&state, &tenant).await;
    let (service, successor) = (Keys::generate(), Keys::generate());
    let creator = channel.creator.public_key().to_hex();
    let upgrade = list_signed(
        &tenant,
        &channel,
        &channel.creator,
        now() + 100,
        &[
            (&successor.public_key().to_hex(), "owner"),
            (&creator, "member"),
        ],
        naming(&service.public_key().to_hex()),
    );
    publish(&state, &tenant, &channel.creator, upgrade)
        .await
        .expect("the owner upgrades the channel and steps down");
    let delete = |keys: &Keys| {
        let event = EventBuilder::new(Kind::Custom(9008), "")
            .tags([Tag::parse(["h", &channel.channel.to_string()]).expect("h tag")])
            .sign_with_keys(keys)
            .expect("sign delete");
        (state.clone(), tenant.clone(), keys.clone(), event)
    };
    let (s, t, k, e) = delete(&channel.creator);
    let refused = publish(&s, &t, &k, e).await;
    assert!(refused.is_err(), "the demoted creator: {refused:?}");
    let deleted = |state: &Arc<AppState>| {
        let (state, tenant, channel) = (state.clone(), tenant.clone(), channel.channel);
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT deleted_at IS NOT NULL FROM channels WHERE community_id = $1 AND id = $2",
            )
            .bind(tenant.community().as_uuid())
            .bind(channel)
            .fetch_one(state.db.pool())
            .await
            .expect("channel row")
        }
    };
    assert!(!deleted(&state).await);
    let (s, t, k, e) = delete(&successor);
    publish(&s, &t, &k, e)
        .await
        .expect("the owner the list names deletes the channel");
    assert!(deleted(&state).await);
}

/// A relay with the flag off takes no upgrade, answering as it always has for a
/// kind:39002 of an ordinary channel, but still takes a handoff: the flag gates
/// what a channel may become, never what a channel with an authority may do.
/// Mutation: ignore the flag in `list_channel` or in `accept_list` → the first
/// half goes RED; gate the handoff on the flag → the second half goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_flag_gates_an_upgrade_and_never_a_handoff() {
    let on = with_flag(&state().await, true);
    let off = with_flag(&on, false);
    let tenant = community(&off, "authority-list-flag").await;
    let channel = ordinary_of(&on, &tenant).await;
    let owner = channel.creator.public_key().to_hex();
    // The relay's own list is dated now; the upgrade must be newer.
    let t = now() + 100;
    let service = Keys::generate();
    let service_hex = service.public_key().to_hex();
    let before = channel_state(&off, &tenant, channel.channel).await;
    let upgrade = list_signed(
        &tenant,
        &channel,
        &channel.creator,
        t,
        &[(&owner, "owner")],
        naming(&service_hex),
    );
    refused_with(
        publish(&off, &tenant, &channel.creator, upgrade.clone()).await,
        "restricted: relay-only kind",
    );
    assert_eq!(channel_state(&off, &tenant, channel.channel).await, before);

    // The same list is taken once the flag is on, so the refusal was the flag.
    publish(&on, &tenant, &channel.creator, upgrade)
        .await
        .expect("accepted with the flag on");

    // With the flag off the authority still hands the channel on.
    let carrier = Sealed {
        authority: service.clone(),
        creator: channel.creator.clone(),
        channel: channel.channel,
    };
    let back = list_signed(
        &tenant,
        &carrier,
        &service,
        t + 20,
        &[(&owner, "owner")],
        naming("none"),
    );
    publish(&off, &tenant, &service, back)
        .await
        .expect("a handoff is taken with the flag off");
    let metadata = group_state_tags(&off, &tenant, channel.channel, 39000).await;
    assert!(!metadata.iter().any(|tag| tag[0] == "membership_authority"));
}

/// An upgrade naming `none`, or a key that is no point on the curve, is
/// malformed input: `invalid:` with the reason, as the rest of ingest answers
/// it, and nothing is written. A refusal that depends on the channel or the
/// signer stays `restricted:`.
/// Mutation: answer every refusal `restricted:` again → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_naming_no_usable_authority_is_invalid_input() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-invalid").await;
    let channel = ordinary_of(&state, &tenant).await;
    let owner = channel.creator.public_key().to_hex();
    let t = now() + 100;
    let before = channel_state(&state, &tenant, channel.channel).await;
    for (at, value, reason) in [
        (
            t,
            "none".to_string(),
            "invalid: a channel without a membership authority can't be handed to none",
        ),
        (
            t + 1,
            "0".repeat(64),
            "invalid: membership_authority must name a valid public key",
        ),
    ] {
        let event = list_signed(
            &tenant,
            &channel,
            &channel.creator,
            at,
            &[(&owner, "owner")],
            naming(&value),
        );
        refused_with(
            publish(&state, &tenant, &channel.creator, event).await,
            reason,
        );
        assert_eq!(
            channel_state(&state, &tenant, channel.channel).await,
            before
        );
    }
}

/// Right after a handoff to `none` is acknowledged, the channel's owner reads
/// the relay's re-signed kind:39000, through REQ and through `/query`, for a
/// private channel and an open one. The re-sign commits with the change, so
/// there is no moment at which the channel's metadata is missing or still
/// names the old authority.
/// Mutation: skip the re-sign in the `HandedOff { to: None }` arm of
/// `apply_authority_list` → the metadata read is still the old one, which names
/// the authority, RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_owner_reads_the_re_signed_metadata_right_after_a_handoff_to_none() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-handoff-metadata").await;
    for visibility in ["private", "open"] {
        let sealed = sealed_of(&state, &tenant, "stream", visibility).await;
        let owner = Keys::generate();
        let owner_hex = owner.public_key().to_hex();
        let t = now();
        publish(
            &state,
            &tenant,
            &sealed.authority,
            list(&tenant, &sealed, t - 100, &[(&owner_hex, "owner")]),
        )
        .await
        .expect("first list");
        let filter = serde_json::json!({
            "kinds": [39000],
            "#d": [sealed.channel.to_string()],
        });
        let before = super::group_state_postgres_tests::req_event_ids(
            &state,
            &tenant,
            &owner,
            filter.clone(),
        )
        .await;
        assert_eq!(before.len(), 1, "{visibility}: the owner reads it before");
        let named = group_state_tags(&state, &tenant, sealed.channel, 39000).await;
        assert!(
            named.iter().any(|tag| tag[0] == "membership_authority"),
            "{visibility}: kind:39000 names the authority first"
        );

        let handoff = list_signed(
            &tenant,
            &sealed,
            &sealed.authority,
            t - 90,
            &[(&owner_hex, "owner")],
            naming("none"),
        );
        publish(&state, &tenant, &sealed.authority, handoff)
            .await
            .expect("handoff to none");

        // Read at once, as the owner: the relay's re-signed event, not the old
        // one and not nothing.
        let over_req = super::group_state_postgres_tests::req_event_ids(
            &state,
            &tenant,
            &owner,
            filter.clone(),
        )
        .await;
        let (over_query, _) = http_read(&state, &tenant, &owner, filter).await;
        assert_eq!(over_req.len(), 1, "{visibility}: REQ reads the metadata");
        assert_eq!(over_query, over_req, "{visibility}: /query agrees");
        assert_ne!(over_req, before, "{visibility}: it is the re-signed event");
        let after = group_state_tags(&state, &tenant, sealed.channel, 39000).await;
        assert!(
            !after.iter().any(|tag| tag[0] == "membership_authority"),
            "{visibility}: kind:39000 names no authority: {after:?}"
        );
    }
}

/// A handoff moves the channel's kind:39000 grant at once: right after it is
/// acknowledged, the outgoing authority's unnamed metadata read no longer
/// returns the channel's kind:39000 and the incoming authority's does, with no
/// wait for a cached entry to age out. Both keys read first, so each holds a
/// cached answer the handoff must drop (the outgoing key's grant, the incoming
/// key's empty one).
/// Mutation: skip the grant drops for a changed authority in `accept_list` →
/// the outgoing key still reads it and the incoming key does not (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_moves_the_metadata_grant_without_waiting_for_the_cache() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-handoff-grant").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, incoming) = (Keys::generate(), Keys::generate());
    let owner_hex = owner.public_key().to_hex();
    let t = now();
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(&tenant, &sealed, t - 100, &[(&owner_hex, "owner")]),
    )
    .await
    .expect("first list");
    let unnamed = serde_json::json!({"kinds": [39000]});
    let read = |who: Keys| {
        let (state, tenant, unnamed) = (state.clone(), tenant.clone(), unnamed.clone());
        async move {
            let (ids, _) = http_read(&state, &tenant, &who, unnamed.clone()).await;
            let over_req =
                super::group_state_postgres_tests::req_event_ids(&state, &tenant, &who, unnamed)
                    .await;
            (ids, over_req)
        }
    };
    let before =
        super::authority_metadata_postgres_tests::metadata_id(&state, &tenant, sealed.channel)
            .await;
    let (outgoing_before, _) = read(sealed.authority.clone()).await;
    assert_eq!(outgoing_before, vec![before], "the authority reads it");
    let (incoming_before, _) = read(incoming.clone()).await;
    assert!(
        incoming_before.is_empty(),
        "the incoming key reads nothing yet"
    );

    let handoff = list_signed(
        &tenant,
        &sealed,
        &sealed.authority,
        t - 90,
        &[(&owner_hex, "owner")],
        naming(&incoming.public_key().to_hex()),
    );
    publish(&state, &tenant, &sealed.authority, handoff)
        .await
        .expect("the handoff");
    let current =
        super::authority_metadata_postgres_tests::metadata_id(&state, &tenant, sealed.channel)
            .await;
    let (outgoing_http, outgoing_req) = read(sealed.authority.clone()).await;
    assert!(
        outgoing_http.is_empty() && outgoing_req.is_empty(),
        "the outgoing key reads nothing at once: {outgoing_http:?} {outgoing_req:?}"
    );
    let (incoming_http, incoming_req) = read(incoming).await;
    assert_eq!(incoming_http, vec![current.clone()], "/query");
    assert_eq!(incoming_req, vec![current], "REQ");
}

/// A kind:39002 that cannot be an upgrade (no `membership_authority` tag, or a
/// relay with the flag off) is turned away by the route, without the channel's
/// row lock the write takes. Held by the test, the lock makes the difference
/// visible: the refusal still comes at once, while an upgrade that could apply
/// waits for it.
/// Mutation: drop the tag condition or the flag condition from the upgrade arm
/// of `list_channel` → the matching refusal waits on the lock, RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_list_that_cannot_be_an_upgrade_never_waits_on_the_channel() {
    let on = with_flag(&state().await, true);
    let off = with_flag(&on, false);
    let tenant = community(&on, "authority-list-route").await;
    let channel = ordinary_of(&on, &tenant).await;
    let owner = channel.creator.public_key().to_hex();
    let t = now() + 100;
    let stranger = Keys::generate();
    let carrier = Sealed {
        authority: stranger.clone(),
        creator: channel.creator.clone(),
        channel: channel.channel,
    };
    let plain = list_signed(
        &tenant,
        &carrier,
        &stranger,
        t,
        &[(&owner, "owner")],
        |_| {},
    );
    let naming_one = |at: u64| {
        list_signed(
            &tenant,
            &carrier,
            &stranger,
            at,
            &[(&owner, "owner")],
            naming(&key()),
        )
    };

    let mut holder = state_pool_tx(&on).await;
    sqlx::query("SELECT 1 FROM channels WHERE community_id = $1 AND id = $2 FOR UPDATE")
        .bind(tenant.community().as_uuid())
        .bind(channel.channel)
        .fetch_all(&mut *holder)
        .await
        .expect("hold the channel row");
    let within = |state: &Arc<AppState>, event: Event| {
        let (state, tenant, stranger) = (state.clone(), tenant.clone(), stranger.clone());
        async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                publish(&state, &tenant, &stranger, event),
            )
            .await
        }
    };
    let no_tag = within(&on, plain).await.expect("no wait without a tag");
    refused_with(no_tag, "restricted: relay-only kind");
    let flag_off = within(&off, naming_one(t + 1))
        .await
        .expect("no wait with the flag off");
    refused_with(flag_off, "restricted: relay-only kind");
    assert!(
        within(&on, naming_one(t + 2)).await.is_err(),
        "an upgrade that could apply reaches the channel's lock"
    );
    holder.rollback().await.expect("release");

    // Once it can run, a stranger's upgrade learns no more than any other
    // list for a channel that is not its own.
    refused_with(
        publish(&on, &tenant, &stranger, naming_one(t + 3)).await,
        "restricted: relay-only kind",
    );
    assert_eq!(roster(&on, &tenant, channel.channel).await.len(), 1);
}

/// The authority hands the channel to another key and then to the relay, all
/// through ingest: the outgoing key is out, the next key's lists apply, the
/// handoff lists stay served, and a hand-back to `none` returns the channel to
/// the relay, which signs its own list again, newer than the handoff list.
/// Mutation: skip the re-sign in the handoff arm of `apply_authority_list`
/// → the kind:39000 assertion goes RED; leave `list_channel` routing only the
/// authority's ordinary lists → the first handoff goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_authority_hands_the_channel_on_and_back_to_the_relay() {
    let on = with_flag(&state().await, true);
    let state = with_flag(&on, false);
    let tenant = community(&state, "authority-list-handoff").await;
    let sealed = sealed(&on, &tenant).await;
    let (owner, member) = (key(), key());
    let next = Keys::generate();
    let t = now();
    let reader = Keys::generate();
    let reader_hex = reader.public_key().to_hex();
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 100,
            &[(&owner, "owner"), (&reader_hex, "member")],
        ),
    )
    .await
    .expect("seed list");
    let filter = serde_json::json!({"kinds": [39000, 39001], "#d": [sealed.channel.to_string()]});
    let mut live = live_reader(&state, &tenant, &reader, filter).await;

    // Dated ahead, so a re-sign is dated one second past what it replaces and
    // the number of re-signs shows in the date.
    sqlx::query(
        "UPDATE events SET created_at = created_at + interval '300 seconds' \
         WHERE community_id = $1 AND channel_id = $2 AND kind IN (39000, 39001) \
         AND deleted_at IS NULL",
    )
    .bind(tenant.community().as_uuid())
    .bind(sealed.channel)
    .execute(state.db.pool())
    .await
    .expect("date group state ahead");
    let (before_39000, before_39001) = (
        created(&state, &tenant, sealed.channel, 39000).await,
        created(&state, &tenant, sealed.channel, 39001).await,
    );

    // To another key, with the flag off.
    let handoff = list_signed(
        &tenant,
        &sealed,
        &sealed.authority,
        t - 90,
        &[
            (&owner, "owner"),
            (&member, "member"),
            (&reader_hex, "member"),
        ],
        naming(&next.public_key().to_hex()),
    );
    publish(&state, &tenant, &sealed.authority, handoff.clone())
        .await
        .expect("a handoff is accepted");
    assert_eq!(roster(&state, &tenant, sealed.channel).await.len(), 3);
    // The relay's re-signed group state reaches a member's live subscription.
    let kinds_seen = live_frames(&mut live).await;
    assert_eq!(
        kinds_seen
            .iter()
            .filter(|(verb, _)| verb == "EVENT")
            .count(),
        2,
        "kind:39000 and kind:39001 follow the handoff: {kinds_seen:?}"
    );
    let metadata = group_state_tags(&state, &tenant, sealed.channel, 39000).await;
    assert!(
        metadata
            .iter()
            .any(|tag| tag[..] == ["membership_authority", next.public_key().to_hex().as_str()]),
        "{metadata:?}"
    );
    // One re-sign each, made in the handoff's own transaction and not again
    // after it.
    assert_eq!(
        created(&state, &tenant, sealed.channel, 39000).await,
        before_39000 + 1
    );
    assert_eq!(
        created(&state, &tenant, sealed.channel, 39001).await,
        before_39001 + 1
    );
    // The outgoing key is out.
    refused_with(
        publish(
            &state,
            &tenant,
            &sealed.authority,
            list(&tenant, &sealed, t - 80, &[(&owner, "owner")]),
        )
        .await,
        "restricted: relay-only kind",
    );

    // The next key hands the channel to the relay.
    let carrier = Sealed {
        authority: next.clone(),
        creator: sealed.creator.clone(),
        channel: sealed.channel,
    };
    let to_none = list_signed(
        &tenant,
        &carrier,
        &next,
        t - 70,
        &[(&owner, "owner"), (&reader_hex, "member")],
        naming("none"),
    );
    publish(&state, &tenant, &next, to_none.clone())
        .await
        .expect("a handoff to none is accepted");
    assert_eq!(
        created(&state, &tenant, sealed.channel, 39000).await,
        before_39000 + 2
    );
    let metadata = group_state_tags(&state, &tenant, sealed.channel, 39000).await;
    assert!(
        !metadata.iter().any(|tag| tag[0] == "membership_authority"),
        "kind:39000 names no authority: {metadata:?}"
    );
    let relay_hex = state.relay_keypair.public_key().to_hex();
    let lists = lists_of(&state, &tenant, sealed.channel).await;
    let relays: Vec<_> = lists
        .iter()
        .filter(|(signer, _)| *signer == relay_hex)
        .collect();
    assert_eq!(relays.len(), 1, "the relay signs its list again: {lists:?}");
    assert!(
        lists.iter().any(|(_, id)| id == to_none.id.as_bytes()),
        "the handoff list stays served"
    );
    let relay_created: i64 = sqlx::query_scalar(
        "SELECT created_at::bigint FROM (SELECT EXTRACT(EPOCH FROM created_at) AS created_at \
         FROM events WHERE id = $1) e",
    )
    .bind(&relays[0].1)
    .fetch_one(state.db.pool())
    .await
    .expect("relay list time");
    assert!(
        relay_created > to_none.created_at.as_secs() as i64,
        "the relay's list is newer than the handoff list"
    );
    assert_eq!(roster(&state, &tenant, sealed.channel).await.len(), 2);
}

/// Every live kind:39002 of the channel that `reader` finds by `#d` over REQ,
/// over `/query` and over `/count`, sorted; each route must agree.
async fn lists_read_by(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    channel: Uuid,
    label: &str,
) -> Vec<String> {
    let channel = channel.to_string();
    let mut by_req = list_ids(state, tenant, reader, "#d", &channel).await;
    by_req.sort();
    let (over_http, counted) = http_read(
        state,
        tenant,
        reader,
        serde_json::json!({"kinds": [39002], "#d": [channel]}),
    )
    .await;
    assert_eq!(over_http, by_req, "{label}: /query agrees with REQ");
    assert_eq!(counted, by_req.len() as u64, "{label}: /count agrees");
    by_req
}

fn sorted_ids(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

/// A private channel serves every list it keeps for a key besides the relay,
/// to the readers each list's own rule gives: after a handoff the outgoing
/// key's list and the new authority's are both served, and a key reads the
/// lists that name it or that removed it, the authority reads all, a writer
/// (named, or removed while one) none. Over REQ, `/query` and `/count`, by `#d`
/// and by author.
/// Mutation: serve only the current authority's list again (the signer test in
/// `push_pubkey_filter`) → the handoff list goes missing, RED; drop the id
/// narrowing from the member-list arm of `push_channel_scope` → the second
/// list leaks to the key that only the first names, RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_list_is_served_to_its_own_readers() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-handoff-reads").await;
    let sealed = sealed(&state, &tenant).await;
    let b = Keys::generate();
    let carrier = Sealed {
        authority: b.clone(),
        creator: sealed.creator.clone(),
        channel: sealed.channel,
    };
    let (owner, kept, dropped, dropped_writer, named_writer, stranger) = (
        Keys::generate(),
        Keys::generate(),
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
                (&hex(&kept), "member"),
                (&hex(&dropped), "member"),
                (&hex(&dropped_writer), "writer"),
            ],
        ),
    )
    .await
    .expect("first list");
    let handoff = list_signed(
        &tenant,
        &sealed,
        &sealed.authority,
        t - 90,
        &[
            (&hex(&owner), "owner"),
            (&hex(&kept), "member"),
            (&hex(&named_writer), "writer"),
        ],
        naming(&hex(&b)),
    );
    publish(&state, &tenant, &sealed.authority, handoff.clone())
        .await
        .expect("handoff");
    let channel = sealed.channel;
    let h = handoff.id.to_hex();
    let read = |who: &Keys, label: &'static str| {
        let (state, tenant, who) = (state.clone(), tenant.clone(), who.clone());
        async move { lists_read_by(&state, &tenant, &who, channel, label).await }
    };
    assert_eq!(read(&b, "new authority").await, vec![h.clone()]);
    assert_eq!(read(&owner, "owner").await, vec![h.clone()]);
    assert_eq!(read(&kept, "member").await, vec![h.clone()]);
    assert_eq!(read(&dropped, "removed").await, vec![h.clone()]);
    for (who, label) in [
        (&dropped_writer, "removed writer"),
        (&named_writer, "named writer"),
        (&sealed.authority, "outgoing authority"),
        (&stranger, "stranger"),
    ] {
        assert!(read(who, label).await.is_empty(), "{label}");
    }

    // By author: the outgoing key's list, found where a reader pinned to it
    // looks.
    let by_author = |who: &Keys| {
        let (state, tenant, who) = (state.clone(), tenant.clone(), who.clone());
        let author = hex(&sealed.authority);
        async move {
            sorted_ids(
                super::group_state_postgres_tests::req_event_ids(
                    &state,
                    &tenant,
                    &who,
                    serde_json::json!({"kinds": [39002], "authors": [author]}),
                )
                .await,
            )
        }
    };
    assert_eq!(by_author(&dropped).await, vec![h.clone()]);
    assert!(by_author(&stranger).await.is_empty());

    // B publishes a list that drops `kept`: the handoff list is no longer the
    // current one, so a read that names no author is served B's alone, and the
    // handoff list is found by its author, as a reader pinned to the outgoing
    // key looks.
    let current = list_signed(
        &tenant,
        &carrier,
        &b,
        t - 80,
        &[(&hex(&owner), "owner")],
        |_| {},
    );
    publish(&state, &tenant, &b, current.clone())
        .await
        .expect("the new authority's list");
    let c = current.id.to_hex();
    assert_eq!(read(&b, "authority").await, vec![c.clone()]);
    assert_eq!(read(&owner, "owner").await, vec![c.clone()]);
    assert_eq!(
        read(&kept, "removed by the current list, named by the other").await,
        vec![c.clone()]
    );
    assert!(
        read(&dropped, "removed by the handoff list")
            .await
            .is_empty(),
        "the handoff list is no longer current, and the current list does not name it"
    );
    assert_eq!(by_author(&dropped).await, vec![h.clone()]);
    // Without a `d` the read finds the same current list, each reader its own.
    let unnamed = |who: &Keys| {
        let (state, tenant, who) = (state.clone(), tenant.clone(), who.clone());
        async move {
            sorted_ids(
                super::group_state_postgres_tests::req_event_ids(
                    &state,
                    &tenant,
                    &who,
                    serde_json::json!({"kinds": [39002]}),
                )
                .await,
            )
        }
    };
    assert_eq!(unnamed(&b).await, vec![c.clone()]);
    assert_eq!(unnamed(&owner).await, vec![c.clone()]);
    assert!(unnamed(&dropped).await.is_empty());
    assert!(unnamed(&stranger).await.is_empty());
    assert!(read(&named_writer, "named writer").await.is_empty());
    assert!(read(&sealed.authority, "outgoing authority")
        .await
        .is_empty());
}

/// An owner's upgrade naming another key is kept like a handoff list: once the
/// new authority has published, the owner's list is still live in the owner's
/// own coordinate, so it stays served, to the readers its own rule gives (the
/// keys it names and the keys it removed, never a writer, and the authority as
/// it is now), and it cannot be deleted by a kind:5 or a kind:9005.
/// Mutation: record an upgrade as an ordinary row (`handoff: false` for
/// `AuthorityChange::Upgraded`) → the row is pruned once the service publishes,
/// the upgrade list is no longer served or protected, RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upgrade_list_is_served_and_protected_after_the_service_publishes() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-upgrade-kept").await;
    let creator = Keys::generate();
    let channel_id = super::group_state_postgres_tests::create_channel(
        &state,
        &tenant,
        &creator,
        &[&["visibility", "private"]],
    )
    .await;
    let channel = Sealed {
        authority: creator.clone(),
        creator: creator.clone(),
        channel: channel_id,
    };
    let (service, kept, dropped, named_writer, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let hex = |k: &Keys| k.public_key().to_hex();
    for who in [&kept, &dropped] {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, 'member')",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel_id)
        .bind(who.public_key().to_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .expect("plant member");
    }
    let owner = hex(&creator);
    let t = now() + 100;
    let upgrade = list_signed(
        &tenant,
        &channel,
        &creator,
        t,
        &[
            (&owner, "owner"),
            (&hex(&kept), "member"),
            (&hex(&named_writer), "writer"),
        ],
        naming(&hex(&service)),
    );
    publish(&state, &tenant, &creator, upgrade.clone())
        .await
        .expect("upgrade");
    let carrier = Sealed {
        authority: service.clone(),
        creator: creator.clone(),
        channel: channel_id,
    };
    let current = list_signed(
        &tenant,
        &carrier,
        &service,
        t + 20,
        &[(&owner, "owner")],
        |_| {},
    );
    publish(&state, &tenant, &service, current.clone())
        .await
        .expect("the service's list");

    let (u, c) = (upgrade.id.to_hex(), current.id.to_hex());
    let read = |who: &Keys, label: &'static str| {
        let (state, tenant, who) = (state.clone(), tenant.clone(), who.clone());
        async move { lists_read_by(&state, &tenant, &who, channel_id, label).await }
    };
    // A read that names no author is served the current list (the service's)
    // alone, to the keys that list rules; the upgrade list behind it is read by
    // its author's name.
    assert_eq!(read(&service, "the authority").await, vec![c.clone()]);
    assert_eq!(read(&creator, "the owner").await, vec![c.clone()]);
    assert_eq!(
        read(&kept, "named by one, removed by the other").await,
        vec![c.clone()]
    );
    assert!(
        read(&dropped, "removed by the upgrade").await.is_empty(),
        "the upgrade list is no longer current"
    );
    let upgrade_by_author = super::group_state_postgres_tests::req_event_ids(
        &state,
        &tenant,
        &dropped,
        serde_json::json!({
            "kinds": [39002],
            "authors": [creator.public_key().to_hex()],
            "#d": [channel_id.to_string()]
        }),
    )
    .await;
    assert_eq!(upgrade_by_author, vec![u.clone()]);
    assert!(read(&named_writer, "named writer").await.is_empty());
    assert!(read(&stranger, "stranger").await.is_empty());

    // The owner signed it and is an owner: only the rule refuses.
    let refusal = format!(
        "invalid: {}",
        super::membership_authority::MEMBER_LIST_UNDELETABLE
    );
    let channel_text = channel_id.to_string();
    let coordinate = format!("39002:{owner}:{channel_text}");
    refused_with(
        try_publish(&state, &tenant, &creator, 5, &[&["e", &u]]).await,
        &refusal,
    );
    refused_with(
        try_publish(&state, &tenant, &creator, 5, &[&["a", &coordinate]]).await,
        &refusal,
    );
    refused_with(
        try_publish(
            &state,
            &tenant,
            &creator,
            9005,
            &[&["h", &channel_text], &["e", &u]],
        )
        .await,
        &refusal,
    );
}

/// A handoff reaches the people it concerns live: a key the handoff list
/// removed hears it, and the key it hands the channel to hears it before it
/// has published anything. The outgoing key, a stranger and a writer the list
/// removed hear nothing.
/// Mutation: read the authority from the signer instead of the channel's
/// column in `Db::member_list_readers` → the new authority hears nothing, RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_list_reaches_the_incoming_authority_live() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-handoff-live").await;
    let sealed = sealed(&state, &tenant).await;
    let b = Keys::generate();
    let (owner, dropped, dropped_writer, stranger) = (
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
                (&hex(&dropped), "member"),
                (&hex(&dropped_writer), "writer"),
            ],
        ),
    )
    .await
    .expect("first list");
    let filter = serde_json::json!({"kinds": [39002], "#d": [sealed.channel.to_string()]});
    let mut incoming = live_reader(&state, &tenant, &b, filter.clone()).await;
    let mut removed = live_reader(&state, &tenant, &dropped, filter.clone()).await;
    let mut writer = live_reader(&state, &tenant, &dropped_writer, filter.clone()).await;
    let mut outgoing = live_reader(&state, &tenant, &sealed.authority, filter.clone()).await;
    let mut other = live_reader(&state, &tenant, &stranger, filter).await;

    let handoff = list_signed(
        &tenant,
        &sealed,
        &sealed.authority,
        t - 90,
        &[(&hex(&owner), "owner")],
        naming(&hex(&b)),
    );
    publish(&state, &tenant, &sealed.authority, handoff.clone())
        .await
        .expect("handoff");
    let heard = |frames: Vec<(String, String)>| {
        frames
            .into_iter()
            .filter(|(verb, _)| verb == "EVENT")
            .map(|(_, id)| id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        heard(live_frames(&mut incoming).await),
        vec![handoff.id.to_hex()]
    );
    assert_eq!(
        heard(live_frames(&mut removed).await),
        vec![handoff.id.to_hex()]
    );
    assert!(heard(live_frames(&mut writer).await).is_empty());
    assert!(heard(live_frames(&mut outgoing).await).is_empty());
    assert!(heard(live_frames(&mut other).await).is_empty());
}

/// An owner's upgrade reaches the people it concerns live, by the rule of a
/// handoff list: the key it names as the authority, a key it removed and a key
/// it names. A writer it names or removed, and a stranger, hear nothing.
/// Mutation: deliver the list to no reader in `Db::member_list_readers`, or
/// read the authority from the signer instead of the channel's column → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upgrade_list_reaches_its_readers_live() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-upgrade-live").await;
    let creator = Keys::generate();
    let channel_id = super::group_state_postgres_tests::create_channel(
        &state,
        &tenant,
        &creator,
        &[&["visibility", "private"]],
    )
    .await;
    let channel = Sealed {
        authority: creator.clone(),
        creator: creator.clone(),
        channel: channel_id,
    };
    let (service, kept, dropped, dropped_writer, named_writer, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let hex = |k: &Keys| k.public_key().to_hex();
    for (who, role) in [
        (&kept, "member"),
        (&dropped, "member"),
        (&dropped_writer, "writer"),
    ] {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, $4::member_role)",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel_id)
        .bind(who.public_key().to_bytes().as_slice())
        .bind(role)
        .execute(state.db.pool())
        .await
        .expect("plant member");
    }
    let filter = serde_json::json!({"kinds": [39002], "#d": [channel_id.to_string()]});
    let mut incoming = live_reader(&state, &tenant, &service, filter.clone()).await;
    let mut named = live_reader(&state, &tenant, &kept, filter.clone()).await;
    let mut removed = live_reader(&state, &tenant, &dropped, filter.clone()).await;
    let mut removed_writer = live_reader(&state, &tenant, &dropped_writer, filter.clone()).await;
    let mut listed_writer = live_reader(&state, &tenant, &named_writer, filter.clone()).await;
    let mut other = live_reader(&state, &tenant, &stranger, filter).await;

    let owner = hex(&creator);
    let upgrade = list_signed(
        &tenant,
        &channel,
        &creator,
        now() + 100,
        &[
            (&owner, "owner"),
            (&hex(&kept), "member"),
            (&hex(&named_writer), "writer"),
        ],
        naming(&hex(&service)),
    );
    publish(&state, &tenant, &creator, upgrade.clone())
        .await
        .expect("upgrade");
    let heard = |frames: Vec<(String, String)>| {
        frames
            .into_iter()
            .filter(|(verb, _)| verb == "EVENT")
            .map(|(_, id)| id)
            .collect::<Vec<_>>()
    };
    let id = upgrade.id.to_hex();
    assert_eq!(heard(live_frames(&mut incoming).await), vec![id.clone()]);
    assert_eq!(heard(live_frames(&mut named).await), vec![id.clone()]);
    assert_eq!(heard(live_frames(&mut removed).await), vec![id]);
    assert!(heard(live_frames(&mut removed_writer).await).is_empty());
    assert!(heard(live_frames(&mut listed_writer).await).is_empty());
    assert!(heard(live_frames(&mut other).await).is_empty());
}

/// A list the channel keeps for an authority is never deleted, whoever signed
/// it and whoever is the authority now: not by its signer (a kind:5 naming its
/// id or its coordinate), not by an owner (a kind:9005). That holds for the
/// outgoing key's handoff list after the new authority publishes, for the new
/// authority's lists, and for a channel handed back to the relay. A deletion of
/// the relay's own list in an ordinary channel is as it was.
/// Mutation: answer from the channel's current authority instead of what the
/// channel keeps (`Db::is_authority_list`, `Db::has_authority_list`) → the
/// outgoing key's rows go RED; drop the check from the kind:5 `e` branch, the
/// kind:5 `a` branch or the kind:9005 arm → that row goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handoff_list_cannot_be_deleted_either() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-handoff-deletion").await;
    let sealed = sealed(&state, &tenant).await;
    let b = Keys::generate();
    let carrier = Sealed {
        authority: b.clone(),
        creator: sealed.creator.clone(),
        channel: sealed.channel,
    };
    let owner = Keys::generate();
    let hex = |k: &Keys| k.public_key().to_hex();
    // Every list names both authorities as owners, so each may delete its own
    // events and only the rule can refuse them.
    let everyone = [
        (hex(&owner), "owner"),
        (hex(&sealed.authority), "owner"),
        (hex(&b), "owner"),
    ];
    let everyone: Vec<(&str, &str)> = everyone.iter().map(|(k, r)| (k.as_str(), *r)).collect();
    let t = now();
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(&tenant, &sealed, t - 100, &everyone),
    )
    .await
    .expect("first list");
    let handoff = list_signed(
        &tenant,
        &sealed,
        &sealed.authority,
        t - 90,
        &everyone,
        naming(&hex(&b)),
    );
    publish(&state, &tenant, &sealed.authority, handoff.clone())
        .await
        .expect("handoff");
    let refusal = format!(
        "invalid: {}",
        super::membership_authority::MEMBER_LIST_UNDELETABLE
    );
    let channel = sealed.channel.to_string();
    let attempts = |_label: &'static str, signer: Keys, list: Event| {
        let (state, tenant, refusal, channel) = (
            state.clone(),
            tenant.clone(),
            refusal.clone(),
            channel.clone(),
        );
        let owner = owner.clone();
        async move {
            let (id, coordinate) = (
                list.id.to_hex(),
                format!("39002:{}:{channel}", list.pubkey.to_hex()),
            );
            refused_with(
                try_publish(&state, &tenant, &signer, 5, &[&["e", &id]]).await,
                &refusal,
            );
            refused_with(
                try_publish(&state, &tenant, &signer, 5, &[&["a", &coordinate]]).await,
                &refusal,
            );
            let nine_thousand_five: &[&[&str]] = &[&["h", &channel], &["e", &id]];
            refused_with(
                try_publish(&state, &tenant, &owner, 9005, nine_thousand_five).await,
                &refusal,
            );
        }
    };

    attempts(
        "handoff list, new authority silent",
        sealed.authority.clone(),
        handoff.clone(),
    )
    .await;

    let current = list_signed(&tenant, &carrier, &b, t - 80, &everyone, |_| {});
    publish(&state, &tenant, &b, current.clone())
        .await
        .expect("the new authority's list");
    attempts(
        "handoff list, new authority published",
        sealed.authority.clone(),
        handoff.clone(),
    )
    .await;
    attempts("current list", b.clone(), current).await;

    // Back with the relay, both of those lists are still kept.
    let to_none = list_signed(&tenant, &carrier, &b, t - 70, &everyone, naming("none"));
    publish(&state, &tenant, &b, to_none.clone())
        .await
        .expect("handoff to none");
    attempts("handoff to none", b.clone(), to_none).await;
    attempts(
        "first handoff list after none",
        sealed.authority.clone(),
        handoff,
    )
    .await;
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

/// A creator that is its channel's authority tags every list it signs with its
/// own key. Such a list is an ordinary one, flag on or off: it applies the
/// membership and nothing else. The column stays, kind:39000 and kind:39001 are
/// not signed again for a list that changes nothing, the list's history row is not a handoff, and a pending
/// request is untouched.
/// Mutation: route a list that names its own signer through the upgrade arm of
/// `list_channel` (or count it as a change in `apply_authority_list`) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_creator_authority_naming_itself_publishes_an_ordinary_list() {
    let on = with_flag(&state().await, true);
    let off = with_flag(&on, false);
    let tenant = community(&on, "authority-list-creator-self").await;
    let channel = ordinary_of(&on, &tenant).await;
    let creator = channel.creator.clone();
    let owner = creator.public_key().to_hex();
    let (member, other) = (key(), key());
    let t = now() + 100;
    // The creator becomes its own authority by an upgrade naming itself.
    let upgrade = list_signed(
        &tenant,
        &channel,
        &creator,
        t,
        &[(&owner, "owner")],
        naming(&owner),
    );
    publish(&on, &tenant, &creator, upgrade)
        .await
        .expect("the creator upgrades to itself");

    // A request waits for the authority to decide it.
    let joiner = Keys::generate();
    let channel_text = channel.channel.to_string();
    try_publish(&on, &tenant, &joiner, 9021, &[&["h", &channel_text]])
        .await
        .expect("a join is stored as pending");
    let pending = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM membership_authority_requests \
             WHERE community_id = $1 AND channel_id = $2 AND decision_id IS NULL",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel.channel)
        .fetch_one(on.db.pool())
        .await
        .expect("pending requests")
    };
    assert_eq!(pending().await, 1);
    let live_state = || async {
        sqlx::query_as::<_, (i32, Vec<u8>)>(
            "SELECT kind, id FROM events WHERE community_id = $1 AND channel_id = $2 \
               AND kind IN (39000, 39001) AND deleted_at IS NULL ORDER BY kind",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel.channel)
        .fetch_all(on.db.pool())
        .await
        .expect("live group state")
    };
    assert_eq!(live_state().await.len(), 2);

    let mut roster_now = vec![(owner.clone(), "owner")];
    for (state, at, who, label) in [
        (&on, t + 10, &member, "flag on"),
        (&off, t + 20, &other, "flag off"),
    ] {
        let state_before = live_state().await;
        // The same roster, newer: nothing changes, so nothing is signed again.
        let same = list_signed(
            &tenant,
            &channel,
            &creator,
            at,
            &roster_now
                .iter()
                .map(|(k, r)| (k.as_str(), *r))
                .collect::<Vec<_>>(),
            naming(&owner),
        );
        publish(state, &tenant, &creator, same)
            .await
            .unwrap_or_else(|error| panic!("{label}: an ordinary list: {error}"));
        assert_eq!(live_state().await, state_before, "{label}: no re-sign");

        // A list that adds a member applies it as any authority's list does.
        let tagged = list_signed(
            &tenant,
            &channel,
            &creator,
            at + 1,
            &roster_now
                .iter()
                .map(|(k, r)| (k.as_str(), *r))
                .chain([(who.as_str(), "member")])
                .collect::<Vec<_>>(),
            naming(&owner),
        );
        publish(state, &tenant, &creator, tagged.clone())
            .await
            .unwrap_or_else(|error| panic!("{label}: an ordinary list: {error}"));
        assert!(
            roster(state, &tenant, channel.channel)
                .await
                .iter()
                .any(|(key, _)| key == who),
            "{label}: the membership applies"
        );
        let column: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT membership_authority FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel.channel)
        .fetch_one(on.db.pool())
        .await
        .expect("column");
        assert_eq!(
            column,
            Some(creator.public_key().to_bytes().to_vec()),
            "{label}: the authority stays"
        );
        let metadata = group_state_tags(state, &tenant, channel.channel, 39000).await;
        assert!(
            metadata
                .iter()
                .any(|tag| tag[..] == ["membership_authority", owner.as_str()]),
            "{label}: kind:39000 still names the creator: {metadata:?}"
        );
        let row: (bool,) = sqlx::query_as(
            "SELECT handoff FROM membership_authority_lists \
             WHERE community_id = $1 AND channel_id = $2 AND list_id = $3",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel.channel)
        .bind(tagged.id.as_bytes().as_slice())
        .fetch_one(on.db.pool())
        .await
        .expect("kept row");
        assert!(!row.0, "{label}: not a handoff row");
        assert_eq!(pending().await, 1, "{label}: the request is untouched");
        roster_now.push((who.clone(), "member"));
    }
}

/// A private channel its creator X created with X as the authority, and the
/// creator's lists as a carrier for the builders.
async fn creator_authority_channel(state: &Arc<AppState>, tenant: &TenantContext) -> Sealed {
    let creator = Keys::generate();
    let channel = super::group_state_postgres_tests::create_channel(
        state,
        tenant,
        &creator,
        &[
            &["channel_type", "stream"],
            &["visibility", "private"],
            &["membership_authority", &creator.public_key().to_hex()],
        ],
    )
    .await;
    Sealed {
        authority: creator.clone(),
        creator,
        channel,
    }
}

/// The channel's authority column, in hex.
async fn authority_column(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
) -> Option<String> {
    sqlx::query_scalar::<_, Option<Vec<u8>>>(
        "SELECT membership_authority FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_one(state.db.pool())
    .await
    .expect("column")
    .map(hex::encode)
}

/// The ids of the channel's live kind:39000 and kind:39001, by kind.
async fn live_metadata_ids(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
) -> Vec<(i32, Vec<u8>)> {
    sqlx::query_as::<_, (i32, Vec<u8>)>(
        "SELECT kind, id FROM events WHERE community_id = $1 AND channel_id = $2 \
         AND kind IN (39000, 39001) AND deleted_at IS NULL ORDER BY kind",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_all(state.db.pool())
    .await
    .expect("live group state")
}

/// A creator that is its channel's authority self-tags every list but a
/// handoff, whose tag names the next key. The relay does not enforce the
/// self-tag, and a handoff is a handoff whoever the authority is: the column
/// becomes the next key, kind:39000 and kind:39001 are signed again, the
/// creator's later lists are refused, and the next key's list applies.
/// Mutation: treat a creator-authority's tagged list as always ordinary (never
/// a handoff) in `apply_authority_list` → this and the hand-back test go RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_creator_authority_hands_the_channel_to_another_key() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-creator-handoff").await;
    let channel = creator_authority_channel(&state, &tenant).await;
    let (creator, next) = (channel.creator.clone(), Keys::generate());
    let (owner, member, added) = (creator.public_key().to_hex(), key(), key());
    let t = now();
    publish(
        &state,
        &tenant,
        &creator,
        list_signed(
            &tenant,
            &channel,
            &creator,
            t - 100,
            &[(&owner, "owner"), (&member, "member")],
            naming(&owner),
        ),
    )
    .await
    .expect("a self-tagged list is an ordinary list");
    assert_eq!(
        authority_column(&state, &tenant, channel.channel).await,
        Some(owner.clone())
    );
    let before = live_metadata_ids(&state, &tenant, channel.channel).await;

    let handoff = list_signed(
        &tenant,
        &channel,
        &creator,
        t - 90,
        &[(&owner, "owner"), (&member, "member")],
        naming(&next.public_key().to_hex()),
    );
    publish(&state, &tenant, &creator, handoff.clone())
        .await
        .expect("the creator's handoff is accepted");
    assert_eq!(
        authority_column(&state, &tenant, channel.channel).await,
        Some(next.public_key().to_hex()),
        "the column is the next key"
    );
    let after = live_metadata_ids(&state, &tenant, channel.channel).await;
    assert_eq!(after.len(), 2);
    for ((kind, was), (_, now_id)) in before.iter().zip(&after) {
        assert_ne!(was, now_id, "kind:{kind} is signed again");
    }
    let metadata = group_state_tags(&state, &tenant, channel.channel, 39000).await;
    assert!(
        metadata
            .iter()
            .any(|tag| tag[..] == ["membership_authority", next.public_key().to_hex().as_str()]),
        "kind:39000 names the next key: {metadata:?}"
    );
    assert!(
        lists_of(&state, &tenant, channel.channel)
            .await
            .iter()
            .any(|(_, id)| id == handoff.id.as_bytes()),
        "the handoff list stays served"
    );

    // The creator is no longer the authority.
    refused_with(
        publish(
            &state,
            &tenant,
            &creator,
            list_signed(
                &tenant,
                &channel,
                &creator,
                t - 80,
                &[(&owner, "owner")],
                naming(&owner),
            ),
        )
        .await,
        "restricted: relay-only kind",
    );
    // The next key's list applies.
    let carrier = Sealed {
        authority: next.clone(),
        creator: creator.clone(),
        channel: channel.channel,
    };
    publish(
        &state,
        &tenant,
        &next,
        list_signed(
            &tenant,
            &carrier,
            &next,
            t - 70,
            &[(&owner, "owner"), (&added, "member")],
            naming(&next.public_key().to_hex()),
        ),
    )
    .await
    .expect("the next key's list applies");
    let mut expected = vec![
        (owner.clone(), "owner".to_string()),
        (added, "member".to_string()),
    ];
    expected.sort();
    assert_eq!(roster(&state, &tenant, channel.channel).await, expected);
}

/// A creator that is its channel's authority hands the channel back to the
/// relay: the channel is the relay's again, and the relay's first kind:39002
/// is signed in the same step, with the handoff list's members and roles,
/// dated past it, and with no `membership_authority` tag.
/// Mutation: as `a_creator_authority_hands_the_channel_to_another_key`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_creator_authority_hands_the_channel_back_to_the_relay() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-creator-none").await;
    let channel = creator_authority_channel(&state, &tenant).await;
    let creator = channel.creator.clone();
    let (owner, member) = (creator.public_key().to_hex(), key());
    let t = now();
    publish(
        &state,
        &tenant,
        &creator,
        list_signed(
            &tenant,
            &channel,
            &creator,
            t - 100,
            &[(&owner, "owner")],
            naming(&owner),
        ),
    )
    .await
    .expect("a self-tagged list");
    let before_metadata = live_metadata_ids(&state, &tenant, channel.channel).await;

    let handoff = list_signed(
        &tenant,
        &channel,
        &creator,
        t - 90,
        &[(&owner, "owner"), (&member, "member")],
        naming("none"),
    );
    let started = now();
    publish(&state, &tenant, &creator, handoff.clone())
        .await
        .expect("the creator's handoff to none is accepted");
    let finished = now();
    assert_eq!(
        authority_column(&state, &tenant, channel.channel).await,
        None,
        "the channel is the relay's again"
    );
    let after = live_metadata_ids(&state, &tenant, channel.channel).await;
    for ((kind, was), (_, now_id)) in before_metadata.iter().zip(&after) {
        assert_ne!(was, now_id, "kind:{kind} is signed again");
    }
    let metadata = group_state_tags(&state, &tenant, channel.channel, 39000).await;
    assert!(
        !metadata.iter().any(|tag| tag[0] == "membership_authority"),
        "kind:39000 names no authority: {metadata:?}"
    );

    // The relay's list, in the same step: not the creator's, dated
    // max(now, handoff + 1), the handoff list's members and roles.
    let relay_list: (Vec<Vec<String>>, i64) = {
        let (tags, created): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT tags, EXTRACT(EPOCH FROM created_at)::bigint FROM events \
             WHERE community_id = $1 AND channel_id = $2 AND kind = 39002 \
               AND deleted_at IS NULL AND pubkey <> $3",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel.channel)
        .bind(creator.public_key().to_bytes().as_slice())
        .fetch_one(state.db.pool())
        .await
        .expect("the relay's first list");
        (serde_json::from_value(tags).expect("tags"), created)
    };
    let (tags, created) = relay_list;
    let handoff_at = handoff.created_at.as_secs() as i64;
    assert!(
        created >= (started as i64).max(handoff_at + 1)
            && created <= (finished as i64).max(handoff_at + 1),
        "dated max(now, handoff + 1): {created}"
    );
    assert!(!tags.iter().any(|tag| tag[0] == "membership_authority"));
    assert!(!tags.iter().any(|tag| tag[0] == "valid_until"));
    let mut listed: Vec<(String, String)> = tags
        .iter()
        .filter(|tag| tag[0] == "p")
        .map(|tag| (tag[1].clone(), tag[3].clone()))
        .collect();
    listed.sort();
    let mut expected = vec![
        (owner.clone(), "owner".to_string()),
        (member, "member".to_string()),
    ];
    expected.sort();
    assert_eq!(listed, expected);
    assert!(
        lists_of(&state, &tenant, channel.channel)
            .await
            .iter()
            .any(|(_, id)| id == handoff.id.as_bytes()),
        "the handoff list stays served"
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
        &applied.resigned,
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

async fn state_pool_tx(state: &AppState) -> sqlx::Transaction<'static, sqlx::Postgres> {
    state.db.pool().begin().await.expect("begin")
}

/// The live relay-signed `kind` of `channel`, as its `created_at` in seconds.
async fn created(state: &AppState, tenant: &TenantContext, channel: Uuid, kind: i32) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT EXTRACT(EPOCH FROM created_at)::bigint FROM events WHERE community_id = $1 \
         AND channel_id = $2 AND kind = $3 AND deleted_at IS NULL",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(kind)
    .fetch_one(state.db.pool())
    .await
    .expect("live group state")
}
