//! Postgres-backed tests for what follows an accepted authority list: the
//! durable discovery refresh, and the live effects on the keys it removed or
//! demoted, which run under the channel's membership lock.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};

use super::authority_metadata_postgres_tests::live_reader;
use super::group_state_postgres_tests::{community, create_channel, group_state_tags, state};
use super::membership_authority_list_postgres_tests::{key, list, now, publish, sealed};
use super::membership_authority_postgres_tests::with_flag;
use crate::state::AppState;

/// The policy a list is applied under: no upgrades, the relay's key.
fn policy(state: &AppState) -> buzz_db::membership_authority::AuthorityListPolicy<'_> {
    buzz_db::membership_authority::AuthorityListPolicy {
        relay_keys: &state.relay_keypair,
        allow_upgrade: false,
        mentionable_groups: false,
    }
}

/// What a live connection was sent since the last read: each frame's verb and,
/// for an EVENT, its id.
async fn live_frames(
    frames: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) -> Vec<(String, String)> {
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

/// A list that changes membership queues the durable follow-up that re-signs
/// the channel's discovery events, so a refresh that failed after the commit is
/// done later: the worker finds the relay-signed kind:39001 older than the
/// list (here lost, as a failed refresh leaves it) and signs it again, whose
/// admins follow the list, then the item is gone. A refresh that already
/// happened is left alone (no second re-sign), and a renewal that changes
/// nobody queues nothing.
/// Mutation: drop the enqueue from `apply_authority_list` → no item (RED); make
/// the handler skip the re-sign (always `Done`) → the kind:39001 stays lost
/// (RED); make it re-sign even when fresh → the second half goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_discovery_refresh_after_a_list_is_retried_by_the_worker() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-discovery-retry").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, admin) = (key(), key());
    let t = now();
    let channel = sealed.channel;
    let items = |state: Arc<AppState>| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM outbox WHERE channel_id = $1 AND kind = $2",
        )
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .fetch_one(state.db.pool())
        .await
        .expect("count items")
    };
    let admins = |state: Arc<AppState>, tenant: TenantContext| async move {
        group_state_tags(&state, &tenant, channel, 39001)
            .await
            .into_iter()
            .filter(|tag| tag[0] == "p")
            .map(|tag| tag[1].clone())
            .collect::<Vec<_>>()
    };
    let relay = state.relay_keypair.public_key().to_bytes();
    let live_admin_event_id = |state: Arc<AppState>, tenant: TenantContext| async move {
        sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT id FROM events WHERE community_id = $1 AND channel_id = $2 \
             AND pubkey = $3 AND kind = 39001 AND deleted_at IS NULL \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .bind(relay.as_slice())
        .fetch_one(state.db.pool())
        .await
        .expect("39001 id")
    };
    let live_admin_events = |state: Arc<AppState>, tenant: TenantContext| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id = $2 \
             AND pubkey = $3 AND kind = 39001 AND deleted_at IS NULL",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .bind(relay.as_slice())
        .fetch_one(state.db.pool())
        .await
        .expect("count 39001")
    };

    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 100,
            &[(&owner, "owner"), (&admin, "admin")],
        ),
    )
    .await
    .expect("list");
    assert_eq!(items(state.clone()).await, 1, "a changing list queues one");
    // A renewal that changes nobody queues nothing.
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 90,
            &[(&owner, "owner"), (&admin, "admin")],
        ),
    )
    .await
    .expect("renewal");
    assert_eq!(items(state.clone()).await, 1, "a renewal queues nothing");

    // Make the item due, as it is after its grace.
    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE channel_id = $1 AND kind = $2")
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("due");
    // The inline refresh happened: the worker does not sign again. (The
    // item's second is passed by the time it runs.)
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let id_before = live_admin_event_id(state.clone(), tenant.clone()).await;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut worker = super::authority_discovery_worker::worker(&state);
    worker.tick(&shutdown).await.expect("tick");
    assert_eq!(items(state.clone()).await, 0, "the item is done");
    assert_eq!(
        live_admin_event_id(state.clone(), tenant.clone()).await,
        id_before,
        "a refresh that already happened is not repeated"
    );

    // A failed refresh leaves the old (here: lost) kind:39001. A second list
    // changes the roster and its refresh is lost; the worker restores it.
    let second = list(&tenant, &sealed, t - 80, &[(&owner, "owner")]);
    let write = state
        .db
        .apply_authority_list(
            buzz_db::Scope::Channel(tenant.community(), channel),
            &second,
            now(),
            policy(&state),
        )
        .await
        .expect("the list commits");
    assert!(matches!(
        write,
        buzz_db::membership_authority::AuthorityListWrite::Applied(_)
    ));
    // (The inline refresh never ran, as when it failed.) The relay's
    // kind:39001 still names the admin the list dropped.
    assert!(admins(state.clone(), tenant.clone()).await.contains(&admin));
    assert_eq!(live_admin_events(state.clone(), tenant.clone()).await, 1);
    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE channel_id = $1 AND kind = $2")
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("due");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    worker.tick(&shutdown).await.expect("tick");
    assert_eq!(items(state.clone()).await, 0, "the item is done");
    assert!(
        !admins(state.clone(), tenant.clone()).await.contains(&admin),
        "the worker re-signed the admins to follow the list"
    );
}

/// Two membership changes in one second, the second one's inline refresh
/// failing, leave a kind:39001 stamped past the second change's outbox item
/// (each replacement is stamped one second past the last) that still shows
/// the older roster. The worker does not take that timestamp as proof of a
/// refresh: it compares the live tags with the channel's current roster, signs
/// again what is out of step, and, once the event is in step, leaves it alone.
/// Mutation: make the worker skip an item when the live kind:39001 is newer
/// than the item (the old freshness read) → the stale admin stays (RED); make
/// the re-sign unconditional (`skip_unchanged` false) → the last assertion,
/// that a repeat leaves the event alone, goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn two_changes_in_one_second_with_a_lost_refresh_are_still_repaired() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-discovery-same-second").await;
    let sealed = sealed(&state, &tenant).await;
    let (owner, admin) = (key(), key());
    let t = now();
    let channel = sealed.channel;
    let relay = state.relay_keypair.public_key().to_bytes();
    let community_id = *tenant.community().as_uuid();
    let live = |state: Arc<AppState>| async move {
        sqlx::query_as::<_, (Vec<u8>, chrono::DateTime<chrono::Utc>)>(
            "SELECT id, created_at FROM events WHERE community_id = $1 AND channel_id = $2 \
             AND pubkey = $3 AND kind = 39001 AND deleted_at IS NULL \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(community_id)
        .bind(channel)
        .bind(relay.as_slice())
        .fetch_one(state.db.pool())
        .await
        .expect("39001")
    };
    // The first change: it lands with its inline refresh, and refreshes
    // that follow in the same second stamp the live kind:39001 past it.
    publish(
        &state,
        &tenant,
        &sealed.authority,
        list(
            &tenant,
            &sealed,
            t - 100,
            &[(&owner, "owner"), (&admin, "admin")],
        ),
    )
    .await
    .expect("first list");
    for _ in 0..2 {
        super::side_effects::emit_group_discovery_events(&tenant, &state, channel)
            .await
            .expect("refresh");
    }
    // The second change commits and its inline refresh is lost.
    let second = list(&tenant, &sealed, t - 80, &[(&owner, "owner")]);
    state
        .db
        .apply_authority_list(
            buzz_db::Scope::Channel(tenant.community(), channel),
            &second,
            now(),
            policy(&state),
        )
        .await
        .expect("the second list commits");
    let admins = |state: Arc<AppState>, tenant: TenantContext| async move {
        group_state_tags(&state, &tenant, channel, 39001)
            .await
            .into_iter()
            .filter(|tag| tag[0] == "p")
            .map(|tag| tag[1].clone())
            .collect::<Vec<_>>()
    };
    assert!(
        admins(state.clone(), tenant.clone()).await.contains(&admin),
        "the live kind:39001 still names the admin the second list dropped"
    );
    // The precondition of the race: the live kind:39001 is stamped past the
    // second change's item to the second, so a timestamp compare calls it fresh.
    let item_second: i64 = sqlx::query_scalar(
        "SELECT max(extract(epoch FROM date_trunc('second', created_at)))::bigint \
         FROM outbox WHERE channel_id = $1 AND kind = $2",
    )
    .bind(channel)
    .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
    .fetch_one(state.db.pool())
    .await
    .expect("item second");
    assert!(
        live(state.clone()).await.1.timestamp() > item_second,
        "the live kind:39001 is newer than the item"
    );
    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE channel_id = $1 AND kind = $2")
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("due");
    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut worker = super::authority_discovery_worker::worker(&state);
    worker.tick(&shutdown).await.expect("tick");
    assert!(
        !admins(state.clone(), tenant.clone()).await.contains(&admin),
        "the worker re-signed the admins from the current roster"
    );
    // Once the event shows the roster, a repeat changes nothing.
    let before = live(state.clone()).await.0;
    super::side_effects::refresh_group_discovery_events(&tenant, &state, channel)
        .await
        .expect("repeat");
    assert_eq!(
        live(state.clone()).await.0,
        before,
        "an event already in step is not signed again"
    );
}

/// The live effects of a list that removed a key or demoted it to writer
/// check the key's standing and act on it under the channel's membership
/// advisory lock, the one a list's write and a re-add take (as a kick does), so
/// a later list can't land between the check and the effects. Holding the lock,
/// as a later list's write would, the effects wait (they are not done while it
/// is held); the later list then puts the key back and it opens a subscription;
/// once the lock is released the effects see the key's new standing and do
/// nothing, so it keeps the subscription. Run for both a removal and a demotion
/// to writer.
/// Mutation: read the standing without the fence (the old unfenced read, or
/// `fenced_standing_eviction` returning before it takes the fence) → the effects
/// finish while the lock is held → RED; evict without the `still_removed`
/// check → the new subscription is closed → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_live_effects_of_a_list_wait_for_a_later_lists_lock_and_see_its_result() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-list-fenced-effects").await;
    for demote in [false, true] {
        let sealed = sealed(&state, &tenant).await;
        let (owner, target) = (Keys::generate(), Keys::generate());
        let hex = |k: &Keys| k.public_key().to_hex();
        let t = now();
        let channel = sealed.channel;
        let scope = buzz_db::Scope::Channel(tenant.community(), channel);
        publish(
            &state,
            &tenant,
            &sealed.authority,
            list(
                &tenant,
                &sealed,
                t - 100,
                &[(&hex(&owner), "owner"), (&hex(&target), "member")],
            ),
        )
        .await
        .expect("first list");
        // List 1 removes the key or demotes it to writer, and commits; its
        // live effects have not run.
        let members: Vec<(String, &str)> = if demote {
            vec![(hex(&owner), "owner"), (hex(&target), "writer")]
        } else {
            vec![(hex(&owner), "owner")]
        };
        let pairs: Vec<(&str, &str)> = members.iter().map(|(k, r)| (k.as_str(), *r)).collect();
        let one = list(&tenant, &sealed, t - 80, &pairs);
        let write = state
            .db
            .apply_authority_list(scope.clone(), &one, now(), policy(&state))
            .await
            .expect("list one commits");
        let buzz_db::membership_authority::AuthorityListWrite::Applied(applied) = write else {
            panic!("list one is applied");
        };

        // A later list's write holds the membership lock.
        let fence = state
            .db
            .membership_removal_fence(scope.clone(), &target.public_key().to_bytes())
            .await
            .expect("hold the membership lock");
        let effects = tokio::spawn({
            let (state, tenant) = (state.clone(), tenant.clone());
            let authority = sealed.authority.public_key().to_bytes();
            async move {
                super::side_effects::announce_authority_list(
                    &tenant,
                    &state,
                    channel,
                    &authority,
                    &applied.channel_type,
                    &applied.changes,
                    &applied.resigned,
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            !effects.is_finished(),
            "demote={demote}: the effects wait for the membership lock"
        );

        // The later list puts the key back as a member, and it subscribes.
        sqlx::query(
            "UPDATE channel_members SET removed_at = NULL, role = 'member' \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .bind(target.public_key().to_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .expect("the key is a member again");
        state.invalidate_membership(&tenant, channel, &target.public_key().to_bytes());
        let filter = serde_json::json!({"kinds": [39002], "#d": [channel.to_string()]});
        let mut rx = live_reader(&state, &tenant, &target, filter).await;
        drop(fence);
        effects
            .await
            .expect("the effects finish once the lock is free");

        // The effects found the key's new standing and left its subscription.
        let next = list(
            &tenant,
            &sealed,
            t - 40,
            &[(&hex(&owner), "owner"), (&hex(&target), "member")],
        );
        publish(&state, &tenant, &sealed.authority, next.clone())
            .await
            .expect("a later list");
        assert_eq!(
            live_frames(&mut rx).await,
            vec![("EVENT".to_string(), next.id.to_hex())],
            "demote={demote}: the key keeps its subscription"
        );
    }
}

/// The creator's right to delete an authority channel (kind:9008) lasts until
/// the relay accepts the authority's first list, then only an owner the list
/// names has it. Before: the creator deletes, a stranger can't. After a list
/// is accepted through ingest: the creator, who the list names a plain member,
/// is refused, and the owner it names deletes the channel.
/// Mutation: drop the `NOT EXISTS` list test of
/// `creator_may_delete_authority_channel` → the creator deletes after the list
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_creator_may_delete_an_authority_channel_only_until_its_first_list_is_accepted() {
    use nostr::{EventBuilder, Kind, Tag};
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-creator-delete-list").await;
    let deleted = |state: Arc<AppState>, tenant: TenantContext, channel: uuid::Uuid| async move {
        sqlx::query_scalar::<_, bool>(
            "SELECT deleted_at IS NOT NULL FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .fetch_one(state.db.pool())
        .await
        .expect("channel row")
    };
    let delete = |keys: &Keys, channel: uuid::Uuid| {
        EventBuilder::new(Kind::Custom(9008), "")
            .tags([Tag::parse(["h", &channel.to_string()]).expect("h tag")])
            .sign_with_keys(keys)
            .expect("sign delete")
    };

    // Before any list the creator may, a stranger may not.
    let early = sealed(&state, &tenant).await;
    let stranger = Keys::generate();
    assert!(
        publish(&state, &tenant, &stranger, delete(&stranger, early.channel))
            .await
            .is_err()
    );
    publish(
        &state,
        &tenant,
        &early.creator,
        delete(&early.creator, early.channel),
    )
    .await
    .expect("the creator deletes before the first list");
    assert!(deleted(state.clone(), tenant.clone(), early.channel).await);

    // The first list is accepted: only its owner may.
    let late = sealed(&state, &tenant).await;
    let owner = Keys::generate();
    publish(
        &state,
        &tenant,
        &late.authority,
        list(
            &tenant,
            &late,
            now() - 100,
            &[
                (&owner.public_key().to_hex(), "owner"),
                (&late.creator.public_key().to_hex(), "member"),
            ],
        ),
    )
    .await
    .expect("the first list");
    let refused = publish(
        &state,
        &tenant,
        &late.creator,
        delete(&late.creator, late.channel),
    )
    .await;
    assert!(
        refused.is_err(),
        "the creator after the first list: {refused:?}"
    );
    assert!(!deleted(state.clone(), tenant.clone(), late.channel).await);
    publish(&state, &tenant, &owner, delete(&owner, late.channel))
        .await
        .expect("the listed owner deletes");
    assert!(deleted(state.clone(), tenant.clone(), late.channel).await);
}

/// When the newest live kind `kind` event of `channel` that mentions `who`
/// (or, with `without`, one that does not mention them) was stored.
async fn stored_at(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: uuid::Uuid,
    kind: i32,
    who: &str,
    without: bool,
) -> chrono::DateTime<chrono::Utc> {
    sqlx::query_scalar(
        "SELECT received_at FROM events WHERE community_id = $1 AND kind = $2 \
         AND deleted_at IS NULL AND tags::text LIKE '%' || $3 || '%' \
         AND (tags::text LIKE '%' || $4 || '%') <> $5 \
         ORDER BY created_at DESC, received_at DESC LIMIT 1",
    )
    .bind(tenant.community().as_uuid())
    .bind(kind)
    .bind(channel.to_string())
    .bind(who)
    .bind(without)
    .fetch_one(state.db.pool())
    .await
    .expect("the event")
}

/// A member-added or member-removed notification (kind:44100, 44101) is the
/// cue for the person to read the channel, so what it then reads, the relay's
/// re-signed roster and admin lists, must already be stored when the
/// notification is: a read made on receiving it sees the change. (It was sent
/// first, and on a slow relay the read came back with the old roster and
/// nothing prompted another.) An add and a removal of an ordinary channel, and a
/// list that names an admin, are checked in the order they were stored.
/// Mutation: emit the notifications before the discovery events in
/// `persist_put_user`, `persist_remove_user`'s caller or `announce_authority_list`
/// → the matching assertion is RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_membership_notification_follows_the_re_signed_roster_and_admins() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "notification-after-roster").await;
    let (creator, viewer) = (Keys::generate(), Keys::generate());
    let viewer_hex = viewer.public_key().to_hex();
    let channel = create_channel(&state, &tenant, &creator, &[&["visibility", "private"]]).await;
    let command = |kind: u16| {
        EventBuilder::new(Kind::Custom(kind), "")
            .tags([
                Tag::parse(["h", &channel.to_string()]).expect("h tag"),
                Tag::parse(["p", &viewer_hex]).expect("p tag"),
            ])
            .sign_with_keys(&creator)
            .expect("sign")
    };

    // The add: the roster that names the person is stored before the 44100.
    publish(&state, &tenant, &creator, command(9000))
        .await
        .expect("the add");
    let roster = stored_at(&state, &tenant, channel, 39002, &viewer_hex, false).await;
    let notice = stored_at(&state, &tenant, channel, 44100, &viewer_hex, false).await;
    assert!(roster <= notice, "roster {roster} after the 44100 {notice}");

    // The removal: the roster without them, before the 44101.
    publish(&state, &tenant, &creator, command(9001))
        .await
        .expect("the removal");
    let roster = stored_at(&state, &tenant, channel, 39002, &viewer_hex, true).await;
    let notice = stored_at(&state, &tenant, channel, 44101, &viewer_hex, false).await;
    assert!(roster <= notice, "roster {roster} after the 44101 {notice}");

    // An authority's list that names an admin: the re-signed admin list first.
    let authority_channel = sealed(&state, &tenant).await;
    let (owner, admin) = (key(), key());
    publish(
        &state,
        &tenant,
        &authority_channel.authority,
        list(
            &tenant,
            &authority_channel,
            now() - 50,
            &[(&owner, "owner"), (&admin, "admin")],
        ),
    )
    .await
    .expect("the list");
    let admins = stored_at(
        &state,
        &tenant,
        authority_channel.channel,
        39001,
        &admin,
        false,
    )
    .await;
    let notice = stored_at(
        &state,
        &tenant,
        authority_channel.channel,
        44100,
        &admin,
        false,
    )
    .await;
    assert!(admins <= notice, "admins {admins} after the 44100 {notice}");
}

/// Any write of a roster raises, as a database failure would, until
/// [`lift_roster_fault`].
pub(super) async fn inject_roster_fault(state: &Arc<AppState>) {
    sqlx::query(
        "CREATE OR REPLACE FUNCTION fail_roster_write() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'injected fault: roster re-sign'; END $$",
    )
    .execute(state.db.pool())
    .await
    .expect("fault function");
    sqlx::query(
        "CREATE TRIGGER fail_roster_write BEFORE INSERT ON events \
         FOR EACH ROW WHEN (NEW.kind = 39002) EXECUTE FUNCTION fail_roster_write()",
    )
    .execute(state.db.pool())
    .await
    .expect("fault trigger");
}

pub(super) async fn lift_roster_fault(state: &Arc<AppState>) {
    sqlx::query("DROP TRIGGER fail_roster_write ON events")
        .execute(state.db.pool())
        .await
        .expect("lift the fault");
}

/// The channel's active members in the table, as sorted hex keys.
pub(super) async fn members_table(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: uuid::Uuid,
) -> Vec<String> {
    let mut keys: Vec<String> = sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT pubkey FROM channel_members WHERE community_id = $1 AND channel_id = $2 \
         AND removed_at IS NULL",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_all(state.db.pool())
    .await
    .expect("members")
    .into_iter()
    .map(hex::encode)
    .collect();
    keys.sort();
    keys
}

/// The keys the live roster (kind:39002) names, sorted.
pub(super) async fn roster_keys(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: uuid::Uuid,
) -> Vec<String> {
    let mut keys: Vec<String> = group_state_tags(state, tenant, channel, 39002)
        .await
        .into_iter()
        .filter(|tag| tag[0] == "p")
        .map(|tag| tag[1].clone())
        .collect();
    keys.sort();
    keys
}

/// A kind:9000 or kind:9001 by `creator` for `who` in `channel`.
pub(super) fn command(kind: u16, channel: uuid::Uuid, creator: &Keys, who: &Keys) -> nostr::Event {
    EventBuilder::new(Kind::Custom(kind), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).expect("h tag"),
            Tag::parse(["p", &who.public_key().to_hex()]).expect("p tag"),
        ])
        .sign_with_keys(creator)
        .expect("sign")
}

/// A channel with `first` removed after a failed roster re-sign: the table
/// has no `first`, the live roster still names it, and the removal's refresh
/// is queued. The fault is still in place.
async fn channel_with_a_stale_roster(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    creator: &Keys,
    first: &Keys,
) -> uuid::Uuid {
    let channel = create_channel(state, tenant, creator, &[&["visibility", "private"]]).await;
    publish(
        state,
        tenant,
        creator,
        command(9000, channel, creator, first),
    )
    .await
    .expect("the add");
    assert!(roster_keys(state, tenant, channel)
        .await
        .contains(&first.public_key().to_hex()));
    // The add's own follow-up is done (the worker ran it), so the only item
    // left is the one the removal queues.
    sqlx::query("DELETE FROM outbox WHERE channel_id = $1 AND kind = $2")
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("the add's item is done");
    inject_roster_fault(state).await;
    publish(
        state,
        tenant,
        creator,
        command(9001, channel, creator, first),
    )
    .await
    .expect("the removal commits though its roster could not be signed");
    let first_hex = first.public_key().to_hex();
    assert!(!members_table(state, tenant, channel)
        .await
        .contains(&first_hex));
    assert!(
        roster_keys(state, tenant, channel)
            .await
            .contains(&first_hex),
        "the roster is stale after the failed re-sign"
    );
    channel
}

/// A membership change that a roster re-sign failed after leaves the
/// durable follow-up it queued with the change: the outbox worker alone
/// re-signs the roster from `channel_members`, with no further membership
/// change, and signs nothing when the roster is already in step.
/// Mutation: drop `queue_discovery_refresh` from `remove_member_with_event` or
/// from `put_members_with_event` → no item, the roster stays stale (RED); make the worker skip the roster
/// (`skip_unchanged` with no roster read) → the roster stays stale (RED); sign
/// the roster even when fresh → the second half goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_outbox_retry_alone_re_signs_a_roster_a_failed_re_sign_left_stale() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-heals-by-outbox").await;
    let (creator, first) = (Keys::generate(), Keys::generate());
    let channel = channel_with_a_stale_roster(&state, &tenant, &creator, &first).await;
    lift_roster_fault(&state).await;

    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE channel_id = $1 AND kind = $2")
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("due");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut worker = super::authority_discovery_worker::worker(&state);
    worker.tick(&shutdown).await.expect("tick");
    assert_eq!(
        roster_keys(&state, &tenant, channel).await,
        members_table(&state, &tenant, channel).await,
        "the worker re-signed the roster from the table"
    );
    assert!(!roster_keys(&state, &tenant, channel)
        .await
        .contains(&first.public_key().to_hex()));

    // The roster is in step: a refresh signs nothing again.
    let id_before = roster_event_id(&state, &tenant, channel).await;
    super::side_effects::refresh_group_discovery_events(&tenant, &state, channel)
        .await
        .expect("refresh");
    assert_eq!(
        roster_event_id(&state, &tenant, channel).await,
        id_before,
        "a roster already in step is not signed again"
    );

    // An add whose roster failed to be signed is retried the same way.
    let second = Keys::generate();
    sqlx::query("DELETE FROM outbox WHERE channel_id = $1 AND kind = $2")
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("done");
    inject_roster_fault(&state).await;
    publish(
        &state,
        &tenant,
        &creator,
        command(9000, channel, &creator, &second),
    )
    .await
    .expect("the add commits");
    lift_roster_fault(&state).await;
    assert!(!roster_keys(&state, &tenant, channel)
        .await
        .contains(&second.public_key().to_hex()));
    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE channel_id = $1 AND kind = $2")
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("due");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    worker.tick(&shutdown).await.expect("tick");
    assert_eq!(
        roster_keys(&state, &tenant, channel).await,
        members_table(&state, &tenant, channel).await
    );
    assert!(roster_keys(&state, &tenant, channel)
        .await
        .contains(&second.public_key().to_hex()));
}

async fn roster_event_id(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: uuid::Uuid,
) -> String {
    sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT id FROM events WHERE community_id = $1 AND channel_id = $2 AND kind = 39002 \
         AND deleted_at IS NULL",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_one(state.db.pool())
    .await
    .map(hex::encode)
    .expect("the live roster")
}

/// The channel's active members and roles in the table, sorted.
pub(super) async fn members_with_roles(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: uuid::Uuid,
) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = sqlx::query_as::<_, (Vec<u8>, String)>(
        "SELECT pubkey, role::text FROM channel_members WHERE community_id = $1 \
         AND channel_id = $2 AND removed_at IS NULL",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .fetch_all(state.db.pool())
    .await
    .expect("members")
    .into_iter()
    .map(|(key, role)| (hex::encode(key), role))
    .collect();
    rows.sort();
    rows
}

/// The strong read of a channel's current list that the CLI builds an
/// upgrade from: the members and roles it names, sorted, or the refusal.
pub(super) async fn strong_roster(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    channel: uuid::Uuid,
) -> Result<Vec<(String, String)>, String> {
    let filters = serde_json::json!([{
        "kinds": [39002],
        "#d": [channel.to_string()],
        "consistency": "strong",
    }]);
    let rows =
        crate::api::bridge::query_member_events_as(state, tenant, reader.public_key(), &filters)
            .await
            .map_err(|status| status.to_string())?;
    let mut members: Vec<(String, String)> = rows
        .iter()
        .flat_map(|row| row["tags"].as_array().cloned().unwrap_or_default())
        .filter(|tag| tag[0] == "p")
        .map(|tag| {
            (
                tag[1].as_str().expect("key").to_owned(),
                tag[3].as_str().expect("role").to_owned(),
            )
        })
        .collect();
    members.sort();
    Ok(members)
}

/// A strong read of the channel's current list (`consistency: "strong"`, as the
/// CLI reads the base of an upgrade) compares the relay's roster with
/// `channel_members` and re-signs it first when they differ: after a removal
/// whose re-sign failed it fails (503) while the refresh cannot be done and
/// never answers the stale list; once it can, it answers the roster re-signed
/// from the table, with the removed key out. Nothing about a queued item is
/// consulted.
/// Mutation: skip the refresh in `refresh_stale_member_lists` → the strong
/// read returns the removed key (RED); swallow its failure → the first read
/// returns the stale list instead of failing (RED). (A roster wrongly judged
/// stale costs only a refresh, which signs nothing when the roster is in step:
/// the last assertion holds either way.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_strong_read_of_the_roster_never_serves_a_list_that_a_removal_left_stale() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-strong-read").await;
    let (creator, first) = (Keys::generate(), Keys::generate());
    let first_hex = first.public_key().to_hex();
    let channel = channel_with_a_stale_roster(&state, &tenant, &creator, &first).await;

    let failed = strong_roster(&state, &tenant, &creator, channel).await;
    assert!(failed.is_err(), "a stale list was served: {failed:?}");

    lift_roster_fault(&state).await;
    let members = strong_roster(&state, &tenant, &creator, channel)
        .await
        .expect("the strong read");
    assert!(!members.iter().any(|(key, _)| *key == first_hex));
    assert_eq!(members, members_with_roles(&state, &tenant, channel).await);

    // The roster is in step: a strong read signs nothing.
    let id_before = roster_event_id(&state, &tenant, channel).await;
    strong_roster(&state, &tenant, &creator, channel)
        .await
        .expect("the strong read");
    assert_eq!(roster_event_id(&state, &tenant, channel).await, id_before);
}

/// The same when the retries are used up: the removal's follow-up is gone (the
/// worker gave up, or the item was lost), so nothing queued says the roster
/// is behind, and the strong read still finds it from the table.
/// Mutation: ask whether an outbox item is pending instead of comparing → the
/// stale roster is served (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_strong_read_finds_a_stale_roster_with_no_follow_up_left() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-strong-read-exhausted").await;
    let (creator, first) = (Keys::generate(), Keys::generate());
    let channel = channel_with_a_stale_roster(&state, &tenant, &creator, &first).await;
    sqlx::query("DELETE FROM outbox WHERE channel_id = $1 AND kind = $2")
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("no follow-up");
    lift_roster_fault(&state).await;
    let members = strong_roster(&state, &tenant, &creator, channel)
        .await
        .expect("the strong read");
    assert_eq!(members, members_with_roles(&state, &tenant, channel).await);
    assert!(!members
        .iter()
        .any(|(key, _)| *key == first.public_key().to_hex()));
}

/// The same through a leave (kind:9022, `handle_leave_request` to
/// `Db::remove_member`), which queues no retry: the member's own departure whose
/// roster re-sign failed is not served as a roster that still names them.
/// Mutation: as above → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_strong_read_never_serves_a_roster_that_still_names_someone_who_left() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-strong-read-leave").await;
    let (creator, leaver) = (Keys::generate(), Keys::generate());
    let channel = create_channel(&state, &tenant, &creator, &[&["visibility", "private"]]).await;
    publish(
        &state,
        &tenant,
        &creator,
        command(9000, channel, &creator, &leaver),
    )
    .await
    .expect("the add");
    // A leave queues no follow-up (it removes through `Db::remove_member`), so
    // nothing but the table says the roster is behind.
    sqlx::query("DELETE FROM outbox WHERE channel_id = $1 AND kind = $2")
        .bind(channel)
        .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
        .execute(state.db.pool())
        .await
        .expect("the add's item is done");
    inject_roster_fault(&state).await;
    let leave = EventBuilder::new(Kind::Custom(9022), "")
        .tags([Tag::parse(["h", &channel.to_string()]).expect("h tag")])
        .sign_with_keys(&leaver)
        .expect("sign");
    publish(&state, &tenant, &leaver, leave)
        .await
        .expect("the leave commits though its roster could not be signed");
    let leaver_hex = leaver.public_key().to_hex();
    let queued: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE channel_id = $1 AND kind = $2")
            .bind(channel)
            .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
            .fetch_one(state.db.pool())
            .await
            .expect("count");
    assert_eq!(queued, 0, "a leave queues no retry");
    assert!(!members_table(&state, &tenant, channel)
        .await
        .contains(&leaver_hex));
    assert!(roster_keys(&state, &tenant, channel)
        .await
        .contains(&leaver_hex));

    assert!(strong_roster(&state, &tenant, &creator, channel)
        .await
        .is_err());
    lift_roster_fault(&state).await;
    let members = strong_roster(&state, &tenant, &creator, channel)
        .await
        .expect("the strong read");
    assert!(!members.iter().any(|(key, _)| *key == leaver_hex));
    assert_eq!(members, members_with_roles(&state, &tenant, channel).await);
}

/// A role change on someone who stays a member (member to admin, then back
/// down) changes no timestamp of the table, only the role in the roster, and is
/// caught by comparing content: each stale roster is refused while its
/// re-sign fails, and the read after the fault answers the table's role.
/// Mutation: compare only the keys → the stale role is served (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_strong_read_catches_a_role_change_on_an_active_member() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-strong-read-role").await;
    let (creator, member) = (Keys::generate(), Keys::generate());
    let member_hex = member.public_key().to_hex();
    let channel = create_channel(&state, &tenant, &creator, &[&["visibility", "private"]]).await;
    publish(
        &state,
        &tenant,
        &creator,
        command(9000, channel, &creator, &member),
    )
    .await
    .expect("the add");
    let with_role = |role: &str| {
        EventBuilder::new(Kind::Custom(9000), "")
            .tags([
                Tag::parse(["h", &channel.to_string()]).expect("h tag"),
                Tag::parse(["p", &member_hex]).expect("p tag"),
                Tag::parse(["role", role]).expect("role tag"),
            ])
            .sign_with_keys(&creator)
            .expect("sign")
    };
    for role in ["admin", "member"] {
        inject_roster_fault(&state).await;
        publish(&state, &tenant, &creator, with_role(role))
            .await
            .unwrap_or_else(|e| panic!("the change to {role}: {e}"));
        assert!(
            members_with_roles(&state, &tenant, channel)
                .await
                .contains(&(member_hex.clone(), role.to_owned())),
            "the table has the {role} role"
        );
        assert!(
            strong_roster(&state, &tenant, &creator, channel)
                .await
                .is_err(),
            "the stale role is not served"
        );
        lift_roster_fault(&state).await;
        let members = strong_roster(&state, &tenant, &creator, channel)
            .await
            .expect("the strong read");
        assert!(members.contains(&(member_hex.clone(), role.to_owned())));
        assert_eq!(members, members_with_roles(&state, &tenant, channel).await);
        sqlx::query("DROP FUNCTION fail_roster_write()")
            .execute(state.db.pool())
            .await
            .expect("drop the fault function");
    }
}

/// A channel whose current list is its authority's is read as published: the
/// table follows the list, so a table that differs (here a member removed
/// behind it) is not the list's staleness. The strong read returns the
/// authority's list, signs nothing and does not fail, even where a roster
/// write would.
/// The relay never signs a list for such a channel, so this is a guard on the
/// rule rather than on one line.
/// Mutation: let the comparison run for a channel with an authority and let the
/// relay sign its list (drop the `membership_authority` early return of
/// `store_group_members_event` and the authority skip of `relay_roster_checks`,
/// and its `pubkey` filter) → the refresh is refused and the read fails (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_strong_read_serves_an_authoritys_list_as_published() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-strong-read-authority").await;
    let channel = sealed(&state, &tenant).await;
    let (owner, member) = (key(), key());
    let published = list(
        &tenant,
        &channel,
        now() - 50,
        &[(&owner, "owner"), (&member, "member")],
    );
    publish(&state, &tenant, &channel.authority, published.clone())
        .await
        .expect("the list");
    sqlx::query(
        "UPDATE channel_members SET removed_at = now() WHERE community_id = $1 \
         AND channel_id = $2 AND pubkey = decode($3, 'hex')",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel.channel)
    .bind(&member)
    .execute(state.db.pool())
    .await
    .expect("the table moves ahead of the list");
    inject_roster_fault(&state).await;

    let filters = serde_json::json!([{
        "kinds": [39002],
        "#d": [channel.channel.to_string()],
        "consistency": "strong",
    }]);
    let rows = crate::api::bridge::query_member_events_as(
        &state,
        &tenant,
        channel.authority.public_key(),
        &filters,
    )
    .await
    .expect("the authority's list is served");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], published.id.to_hex());
}

/// A failed post-commit re-sign of a channel's roster (kind:39002) leaves it
/// stale until something re-signs it. The change's queued follow-up does (see
/// `the_outbox_retry_alone_re_signs_a_roster_a_failed_re_sign_left_stale`),
/// and so does the next membership change, which builds the roster from the
/// `channel_members` table under the channel's lock, not from the live event,
/// whether or not the table changed since the failure. No new transaction wraps
/// the re-sign.
/// Mutation: build the roster from the live event's tags instead of the table
/// in `store_group_members_event`, or skip the roster when the table is
/// unchanged → the second assertion is RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_roster_left_stale_by_a_failed_re_sign_is_re_signed_by_the_next_change() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-heals-on-next-change").await;
    let (creator, first, second) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = create_channel(&state, &tenant, &creator, &[&["visibility", "private"]]).await;
    inject_roster_fault(&state).await;
    publish(
        &state,
        &tenant,
        &creator,
        command(9000, channel, &creator, &first),
    )
    .await
    .expect("the add commits though its roster could not be signed");
    assert!(members_table(&state, &tenant, channel)
        .await
        .contains(&first.public_key().to_hex()));
    assert!(
        !roster_keys(&state, &tenant, channel)
            .await
            .contains(&first.public_key().to_hex()),
        "the roster is stale after the failed re-sign"
    );

    // The fault passes; the next change, of someone else, re-signs from the table.
    lift_roster_fault(&state).await;
    publish(
        &state,
        &tenant,
        &creator,
        command(9000, channel, &creator, &second),
    )
    .await
    .expect("the next change");
    assert_eq!(
        roster_keys(&state, &tenant, channel).await,
        members_table(&state, &tenant, channel).await,
        "the roster matches the table"
    );
    assert!(roster_keys(&state, &tenant, channel)
        .await
        .contains(&first.public_key().to_hex()));
}

/// Members added together (here one kind:9000 naming four) share a
/// `joined_at`, so the table does not fix the order it lists them in. A roster
/// that names the same members in another order is the same roster: a strong
/// read serves it as it is, signs nothing and does not fail, even where a
/// roster write would.
/// Mutation: compare the members in order (digest the live list's `p` tags
/// unsorted, or the identity tags in order, in `stale_member_lists`) → the
/// roster is read as stale (RED). (A refresh of a roster that is only
/// reordered signs nothing, so the read still succeeds; the comparison is what
/// is asserted.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_strong_read_does_not_re_sign_a_roster_that_lists_the_same_members_in_another_order() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-strong-read-order").await;
    let creator = Keys::generate();
    let added: Vec<Keys> = (0..4).map(|_| Keys::generate()).collect();
    let channel = create_channel(&state, &tenant, &creator, &[&["visibility", "private"]]).await;
    let mut tags = vec![Tag::parse(["h", &channel.to_string()]).expect("h tag")];
    tags.extend(
        added
            .iter()
            .map(|who| Tag::parse(["p", &who.public_key().to_hex()]).expect("p tag")),
    );
    let bulk = EventBuilder::new(Kind::Custom(9000), "")
        .tags(tags)
        .sign_with_keys(&creator)
        .expect("sign");
    publish(&state, &tenant, &creator, bulk)
        .await
        .expect("the bulk add");

    // The relay signs the roster again with its members in the reverse order.
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    let mut snapshot = state
        .db
        .lock_member_snapshot(
            buzz_db::Scope::Channel(tenant.community(), channel),
            &relay_pubkey,
        )
        .await
        .expect("lock");
    let table_order: Vec<String> = snapshot
        .members
        .iter()
        .map(|member| hex::encode(&member.pubkey))
        .collect();
    assert_eq!(table_order.len(), 5, "the creator and the four");
    let mut reversed = snapshot.members.clone();
    reversed.reverse();
    let tags = buzz_db::channel::group_members_tags(
        &channel.to_string(),
        snapshot.identity.as_ref(),
        &reversed,
    )
    .expect("tags");
    let at = snapshot
        .latest_member_event_timestamp()
        .await
        .expect("the live roster's time")
        .map(|time| time + 1)
        .expect("a live roster");
    let permuted = EventBuilder::new(Kind::Custom(39002), "")
        .tags(tags)
        .allow_self_tagging()
        .custom_created_at(nostr::Timestamp::from(at))
        .sign_with_keys(&state.relay_keypair)
        .expect("sign");
    let (_, inserted) = snapshot
        .replace_member_event(&permuted)
        .await
        .expect("replace");
    assert!(inserted);
    snapshot.release().await.expect("release");
    let before = roster_event_id(&state, &tenant, channel).await;
    assert_eq!(before, permuted.id.to_hex());
    assert_ne!(
        group_state_tags(&state, &tenant, channel, 39002)
            .await
            .into_iter()
            .filter(|tag| tag[0] == "p")
            .map(|tag| tag[1].clone())
            .collect::<Vec<_>>(),
        table_order,
        "the live roster lists the members in another order than the table"
    );

    assert!(
        stale_member_lists(&state, &tenant, &[channel])
            .await
            .is_empty(),
        "the same members in another order are not stale"
    );
    inject_roster_fault(&state).await;
    let members = strong_roster(&state, &tenant, &creator, channel)
        .await
        .expect("the strong read serves the roster as it is");
    assert_eq!(members, members_with_roles(&state, &tenant, channel).await);
    assert_eq!(
        roster_event_id(&state, &tenant, channel).await,
        before,
        "nothing was signed"
    );
    lift_roster_fault(&state).await;
}

/// The sqlx statements run while `work` is polled on this thread.
async fn statements_run<T>(work: impl std::future::Future<Output = T>) -> (T, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracing_subscriber::layer::SubscriberExt;

    struct Counter(Arc<AtomicUsize>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Counter {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().target() == "sqlx::query" {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    let count = Arc::new(AtomicUsize::new(0));
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(Counter(count.clone())),
    );
    let out = work.await;
    drop(guard);
    (out, count.load(Ordering::SeqCst))
}

/// A strong member list read checks every relay-signed list it names, however
/// many: 250 channels (as shipped clients read them) where one roster is stale
/// answers with that one re-signed and every list fresh, and one whose re-sign
/// fails fails the whole read (503). The check is batched: the statements it
/// runs do not grow with the channels named, and it re-signs nothing that is in
/// step.
/// Mutation: look at only the first N channels or none (skip the comparison) →
/// the stale list is served stale (RED); compare one channel per statement →
/// the statement counts differ (RED). (Refreshing a channel that is not stale
/// is harmless by design: the refresh signs nothing for a roster in step, so
/// the last assertions hold either way.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_strong_roster_read_of_many_channels_checks_them_all_in_a_few_statements() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-strong-read-many").await;
    let creator = Keys::generate();
    let victim = Keys::generate();
    let mut channels = Vec::new();
    for _ in 0..250 {
        channels
            .push(create_channel(&state, &tenant, &creator, &[&["visibility", "private"]]).await);
    }
    // The last channel, the furthest a first-N check would miss, goes stale: a
    // member added while the roster write fails.
    let stale = *channels.last().expect("channels");
    inject_roster_fault(&state).await;
    publish(
        &state,
        &tenant,
        &creator,
        command(9000, stale, &creator, &victim),
    )
    .await
    .expect("the add commits though its roster could not be signed");
    let victim_hex = victim.public_key().to_hex();
    assert!(!roster_keys(&state, &tenant, stale)
        .await
        .contains(&victim_hex));
    let before = roster_event_id(&state, &tenant, channels[0]).await;

    let read = |names: &[uuid::Uuid], tag: &str| {
        let filter = serde_json::json!({
            "kinds": [39002],
            tag: names.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
            "consistency": "strong",
        });
        let (state, tenant, creator) = (state.clone(), tenant.clone(), creator.clone());
        async move {
            crate::api::bridge::query_member_events_as(
                &state,
                &tenant,
                creator.public_key(),
                &serde_json::json!([filter]),
            )
            .await
        }
    };
    // The refresh cannot be done: the whole read fails, whichever tag names the
    // channels.
    for tag in ["#d", "#h"] {
        assert_eq!(
            read(&channels, tag).await.expect_err("fails"),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "{tag}"
        );
    }
    lift_roster_fault(&state).await;
    let rows = read(&channels, "#d").await.expect("the 250 channels");
    assert_eq!(rows.len(), 250);
    let served: Vec<String> = rows
        .iter()
        .filter(|row| row["tags"][0][1] == stale.to_string())
        .flat_map(|row| row["tags"].as_array().cloned().unwrap_or_default())
        .filter(|tag| tag[0] == "p")
        .map(|tag| tag[1].as_str().expect("key").to_owned())
        .collect();
    assert!(
        served.contains(&victim_hex),
        "the stale list is served fresh"
    );
    assert_eq!(
        roster_keys(&state, &tenant, stale).await,
        members_table(&state, &tenant, stale).await
    );
    assert_eq!(
        roster_event_id(&state, &tenant, channels[0]).await,
        before,
        "a list that was in step is not signed again"
    );

    // What the check costs does not grow with the channels it names.
    let (few, many) = {
        let (_, few) = statements_run(stale_member_lists(&state, &tenant, &channels[..2])).await;
        let (_, many) = statements_run(stale_member_lists(&state, &tenant, &channels)).await;
        (few, many)
    };
    assert!(few >= 1, "the statements are counted");
    assert_eq!(
        few.max(3),
        many.max(3),
        "{few} statements for 2, {many} for 250"
    );
    assert!(many <= 3, "{many} statements for 250 channels");
}

async fn stale_member_lists(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channels: &[uuid::Uuid],
) -> Vec<uuid::Uuid> {
    crate::handlers::side_effects::stale_member_lists(tenant, state, channels)
        .await
        .expect("the comparison")
}

/// A channel with one member of every role, a created-and-added mix, signed by
/// the builder (the real refresh) and then checked.
async fn channel_with_every_role(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    creator: &Keys,
) -> uuid::Uuid {
    let channel = create_channel(state, tenant, creator, &[&["visibility", "private"]]).await;
    for role in ["owner", "admin", "member", "guest", "bot", "writer"] {
        for _ in 0..2 {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                 VALUES ($1, $2, $3, $4::member_role)",
            )
            .bind(tenant.community().as_uuid())
            .bind(channel)
            .bind(Keys::generate().public_key().to_bytes().as_slice())
            .bind(role)
            .execute(state.db.pool())
            .await
            .expect("a member");
        }
    }
    crate::handlers::side_effects::refresh_group_discovery_events(tenant, state, channel)
        .await
        .expect("the builder signs the roster");
    channel
}

/// The roster check compares a digest of `channel_members` (SQL) with a digest
/// of the `p` tags the builder (`group_members_tags`) wrote, so the two
/// renderings have to agree for every role the table can hold, or a roster in
/// step reads as stale (every read re-signs) or one out of step reads as fresh
/// (a stale list is served). With a member of every role and the roster signed
/// by the builder, the two digests are equal and the channel is fresh; a role
/// change in the table is stale though no key moved; and the check is of the
/// identity too.
/// Mutation: render the role differently on one side (`upper(cm.role::text)` in
/// the table's digest, or the tag's third element instead of its fourth in the
/// list's) → the digests differ (RED); drop the identity comparison → the
/// relabelled channel is fresh (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_members_digest_in_sql_is_the_digest_of_the_roster_the_builder_signs() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-digest-roles").await;
    let creator = Keys::generate();
    let channel = channel_with_every_role(&state, &tenant, &creator).await;
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    let check = |state: Arc<AppState>| {
        let (tenant, relay_pubkey) = (tenant.clone(), relay_pubkey);
        async move {
            state
                .db
                .relay_roster_checks(
                    buzz_db::Scope::Channels(tenant.community(), vec![channel]),
                    &relay_pubkey,
                )
                .await
                .expect("the check")
                .remove(&channel)
                .expect("a relay-signed roster")
        }
    };
    let found = check(state.clone()).await;
    assert_eq!(found.table_members.count, 13, "the creator and twelve");
    assert_eq!(
        found.live_members, found.table_members,
        "same members and roles"
    );
    assert!(stale_member_lists(&state, &tenant, &[channel])
        .await
        .is_empty());

    // The same member, another role: no key moved, and the roster is stale.
    sqlx::query(
        "UPDATE channel_members SET role = 'admin' WHERE community_id = $1 AND channel_id = $2 \
         AND role = 'writer'",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .execute(state.db.pool())
    .await
    .expect("change roles");
    assert_eq!(
        stale_member_lists(&state, &tenant, &[channel]).await,
        vec![channel]
    );
    crate::handlers::side_effects::refresh_group_discovery_events(&tenant, &state, channel)
        .await
        .expect("refresh");
    assert!(stale_member_lists(&state, &tenant, &[channel])
        .await
        .is_empty());

    // The identity is part of the roster: a relabelled channel is stale.
    sqlx::query(
        "UPDATE channels SET labels = ARRAY['renamed'] WHERE community_id = $1 AND id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .execute(state.db.pool())
    .await
    .expect("relabel");
    assert_eq!(
        stale_member_lists(&state, &tenant, &[channel]).await,
        vec![channel]
    );
}

/// What the check reads does not grow with the members: a channel with 5,000
/// of them costs the same statements as one with two, and its members cross
/// from the database as a count and a digest, not as rows.
/// Mutation: read the members as rows (`get_members`-style) → the statement
/// count is unchanged, but the answer carries rows: this asserts the digest's
/// shape instead — a roster with 5,001 members is one fresh digest.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_with_thousands_of_members_is_checked_as_one_digest() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "roster-digest-big").await;
    let creator = Keys::generate();
    let big = create_channel(&state, &tenant, &creator, &[&["visibility", "private"]]).await;
    let small = create_channel(&state, &tenant, &creator, &[&["visibility", "private"]]).await;
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
         SELECT $1, $2, decode(md5(g::text) || md5((g + 1)::text), 'hex'), 'member' \
         FROM generate_series(1, 5000) g",
    )
    .bind(tenant.community().as_uuid())
    .bind(big)
    .execute(state.db.pool())
    .await
    .expect("5,000 members");
    crate::handlers::side_effects::refresh_group_discovery_events(&tenant, &state, big)
        .await
        .expect("the builder signs it");
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    // One call first, so a connection's own setup is not counted.
    stale_member_lists(&state, &tenant, &[small]).await;
    let (checks, many) = statements_run(async {
        state
            .db
            .relay_roster_checks(
                buzz_db::Scope::Channels(tenant.community(), vec![big, small]),
                &relay_pubkey,
            )
            .await
            .expect("the check")
    })
    .await;
    let big_check = checks.get(&big).expect("the big channel");
    assert_eq!(big_check.table_members.count, 5001);
    assert_eq!(big_check.live_members, big_check.table_members);
    assert_eq!(big_check.table_members.digest.len(), 32, "an md5, not rows");
    assert!(many <= 3, "{many} statements");
    assert!(stale_member_lists(&state, &tenant, &[big, small])
        .await
        .is_empty());
}

/// An agent's create makes its owner a co-owner, and an owner's removal of its
/// agent that is the last owner promotes the owner. Both change the membership,
/// so the re-signed kind:39002 showing the owner as owner is stored before the
/// kind:44100 or kind:44101 notification, and the re-sign is queued for the
/// worker as for a kind:9000.
/// Mutations: drop `queue_discovery_refresh` from `add_agent_owner_as_co_owner`
/// → the create's queued assertion is RED; emit the notifications before the
/// discovery events in `handle_create_group` or `persist_remove_user` → the
/// matching order assertion is RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_owner_promotion_is_on_the_roster_before_its_notifications() {
    let state = state().await;
    let tenant = community(&state, "owner-promotion-order").await;
    let (agent, human) = (Keys::generate(), Keys::generate());
    let (agent_hex, human_hex) = (agent.public_key().to_hex(), human.public_key().to_hex());
    let scope = || buzz_db::Scope::Home(tenant.community());
    for keys in [&agent, &human] {
        state
            .db
            .ensure_user(scope(), &keys.public_key().to_bytes())
            .await
            .expect("ensure user");
    }
    // Created before the owner is recorded, so the agent is the only owner.
    let sole = create_channel(
        &state,
        &tenant,
        &agent,
        &[&["visibility", "private"], &["p", &human_hex]],
    )
    .await;
    assert!(state
        .db
        .set_agent_owner(
            scope(),
            &agent.public_key().to_bytes(),
            &human.public_key().to_bytes(),
        )
        .await
        .expect("record owner"));
    let queued = |channel: uuid::Uuid| {
        let state = state.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM outbox WHERE channel_id = $1 AND kind = $2",
            )
            .bind(channel)
            .bind(buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND)
            .fetch_one(state.db.pool())
            .await
            .expect("outbox")
        }
    };
    // The roster naming the human with a role, as stored.
    let owner_row = format!("{human_hex}\", \"\", \"owner");
    let member_row = format!("{human_hex}\", \"\", \"member");

    let created = create_channel(&state, &tenant, &agent, &[&["visibility", "private"]]).await;
    assert_eq!(queued(created).await, 1, "the co-owner's re-sign");
    let roster = stored_at(&state, &tenant, created, 39002, &owner_row, false).await;
    let notice = stored_at(&state, &tenant, created, 44100, &human_hex, false).await;
    assert!(roster <= notice, "roster {roster} after the 44100 {notice}");

    assert_eq!(queued(sole).await, 0);
    // A member before the removal: this finds the row or fails.
    stored_at(&state, &tenant, sole, 39002, &member_row, false).await;
    publish(&state, &tenant, &human, command(9001, sole, &human, &agent))
        .await
        .expect("the owner removes its agent");
    assert_eq!(queued(sole).await, 1, "the removal's re-sign");
    // The signer is promoted on the re-signed roster.
    let roster = stored_at(&state, &tenant, sole, 39002, &owner_row, false).await;
    let notice = stored_at(&state, &tenant, sole, 44101, &agent_hex, false).await;
    assert!(roster <= notice, "roster {roster} after the 44101 {notice}");
}
