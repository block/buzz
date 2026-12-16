//! Postgres-backed tests for republishing channel discovery events (kinds
//! 39000–39002) that a failed post-commit emission left missing.

use std::collections::BTreeMap;
use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::discovery_repair::{
    lookback, lookback_hours_from_env, reconcile_missing_channel_discovery_paged,
    reconcile_untagged_channel_metadata_paged,
};
use super::group_state_postgres_tests::{
    community, create_channel, group_state_tags, http_auth, req_event_ids, state,
};
use super::membership_authority_postgres_tests::with_flag;
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

/// Live relay-signed discovery events of `channel`, by kind, as
/// `(event id, p tags)`.
async fn live_discovery(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
) -> BTreeMap<i32, (Vec<u8>, Vec<String>)> {
    let rows: Vec<(i32, Vec<u8>, serde_json::Value)> = sqlx::query_as(
        "SELECT kind, id, tags FROM events
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3
           AND kind IN (39000, 39001, 39002) AND deleted_at IS NULL",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(state.relay_keypair.public_key().to_bytes().as_slice())
    .fetch_all(state.db.pool())
    .await
    .expect("live discovery");
    let mut live = BTreeMap::new();
    for (kind, id, tags) in rows {
        let mut members: Vec<String> = tags
            .as_array()
            .expect("tags")
            .iter()
            .filter(|tag| tag[0] == "p")
            .map(|tag| tag[1].as_str().expect("p").to_owned())
            .collect();
        members.sort();
        assert!(
            live.insert(kind, (id, members)).is_none(),
            "two live kind:{kind} events"
        );
    }
    live
}

/// Remove `channel`'s discovery events of `kinds`, as a failed emission
/// leaves them.
async fn drop_discovery(state: &AppState, tenant: &TenantContext, channel: Uuid, kinds: &[i32]) {
    sqlx::query(
        "DELETE FROM events WHERE community_id = $1 AND channel_id = $2 AND kind = ANY($3)",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(kinds)
    .execute(state.db.pool())
    .await
    .expect("drop discovery");
}

/// Mark `channel`'s discovery events of `kinds` deleted, as a replacement
/// leaves the events it supersedes. They are dated a minute earlier, as a
/// superseded event is: republished in the same second with the same tags,
/// an event would have the deleted one's id.
async fn soft_delete_discovery(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
    kinds: &[i32],
) {
    sqlx::query(
        "UPDATE events SET deleted_at = NOW(), created_at = created_at - INTERVAL '1 minute'
         WHERE community_id = $1 AND channel_id = $2 AND kind = ANY($3)",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(kinds)
    .execute(state.db.pool())
    .await
    .expect("soft-delete discovery");
}

/// Date `channel` `minutes` ago, so the sweep's in-flight grace and lookback
/// apply to it.
async fn backdate(state: &AppState, tenant: &TenantContext, channel: Uuid, minutes: i32) {
    sqlx::query(
        "UPDATE channels SET created_at = NOW() - make_interval(mins => $3)
         WHERE community_id = $1 AND id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(minutes)
    .execute(state.db.pool())
    .await
    .expect("backdate channel");
}

/// Open the DM of `actor` and `other` with kind:41010.
async fn open_dm(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    other: &Keys,
) -> (Uuid, bool) {
    let event = EventBuilder::new(Kind::Custom(41010), "")
        .tags([
            Tag::parse(["p", &other.public_key().to_hex()]).expect("p"),
            // A unique tag so identical opens are distinct events.
            Tag::parse(["client", &Uuid::new_v4().to_string()]).expect("client"),
        ])
        .sign_with_keys(actor)
        .expect("sign 41010");
    let result = ingest_event(state, tenant, event, http_auth(actor))
        .await
        .unwrap_or_else(|error| panic!("open DM: {error:?}"));
    let response: serde_json::Value =
        serde_json::from_str(result.message.strip_prefix("response:").expect("response"))
            .expect("response json");
    (
        response["channel_id"]
            .as_str()
            .expect("channel_id")
            .parse()
            .expect("uuid"),
        response["created"].as_bool().expect("created"),
    )
}

/// Reopening a DM whose roster is missing publishes it again, with both
/// people, and a reopen of a healthy DM publishes nothing.
/// Mutations: drop the reopen repair → no live kind:39002 → RED; republish
/// unconditionally → the healthy reopen replaces kind:39000 → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reopening_a_dm_republishes_its_missing_roster() {
    let state = state().await;
    let tenant = community(&state, "discovery-reopen").await;
    let alice = Keys::generate();
    let bob = Keys::generate();
    let mut people = vec![alice.public_key().to_hex(), bob.public_key().to_hex()];
    people.sort();

    let (dm, created) = open_dm(&state, &tenant, &alice, &bob).await;
    assert!(created, "the first open creates the DM");
    let healthy = live_discovery(&state, &tenant, dm).await;
    assert_eq!(
        healthy.keys().copied().collect::<Vec<_>>(),
        [39000, 39001, 39002]
    );

    // A healthy reopen writes nothing.
    let (reopened, created) = open_dm(&state, &tenant, &bob, &alice).await;
    assert_eq!((reopened, created), (dm, false));
    assert_eq!(live_discovery(&state, &tenant, dm).await, healthy);

    // The roster is lost, as when emission fails after kind:39000.
    drop_discovery(&state, &tenant, dm, &[39002]).await;
    assert!(!live_discovery(&state, &tenant, dm)
        .await
        .contains_key(&39002));

    let (reopened, created) = open_dm(&state, &tenant, &bob, &alice).await;
    assert_eq!((reopened, created), (dm, false));
    let repaired = live_discovery(&state, &tenant, dm).await;
    let (_, members) = repaired
        .get(&39002)
        .expect("the reopen republishes the roster");
    assert_eq!(members, &people, "the roster names both people");
    assert!(repaired.contains_key(&39000) && repaired.contains_key(&39001));
}

/// The sweep republishes every channel in its window that lacks any
/// discovery kind, across pages, and leaves healthy, too-old and in-flight
/// channels alone.
/// Mutations: check only kind:39000, or count deleted events as live → the
/// partial channel stays without a roster → RED; stop after the first page →
/// a later channel stays broken → RED; start the scan before the lookback or
/// drop the grace bound → the old or the in-flight channel is republished →
/// RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_sweep_republishes_recent_channels_missing_any_discovery_kind() {
    let state = state().await;
    let tenant = community(&state, "discovery-sweep").await;
    let owner = Keys::generate();

    let partial = create_channel(&state, &tenant, &owner, &[]).await;
    let bare = create_channel(&state, &tenant, &owner, &[]).await;
    let healthy = create_channel(&state, &tenant, &owner, &[]).await;
    let too_old = create_channel(&state, &tenant, &owner, &[]).await;
    let in_flight = create_channel(&state, &tenant, &owner, &[]).await;
    for channel in [partial, bare, healthy] {
        backdate(&state, &tenant, channel, 10).await;
    }
    backdate(&state, &tenant, too_old, 120).await;

    // Deleted rows don't count as live.
    soft_delete_discovery(&state, &tenant, partial, &[39001, 39002]).await;
    drop_discovery(&state, &tenant, bare, &[39000, 39001, 39002]).await;
    drop_discovery(&state, &tenant, too_old, &[39002]).await;
    drop_discovery(&state, &tenant, in_flight, &[39002]).await;
    let healthy_before = live_discovery(&state, &tenant, healthy).await;

    // One channel per page, so each repaired channel is on its own page.
    let summary =
        reconcile_missing_channel_discovery_paged(&state, chrono::Duration::minutes(30), 1)
            .await
            .expect("sweep");
    assert!(summary.repaired >= 2, "{summary:?}");

    let all = [39000, 39001, 39002];
    for channel in [partial, bare] {
        let live = live_discovery(&state, &tenant, channel).await;
        assert_eq!(live.keys().copied().collect::<Vec<_>>(), all, "{channel}");
        assert_eq!(
            live[&39002].1,
            vec![owner.public_key().to_hex()],
            "the roster names the owner"
        );
    }
    assert_eq!(
        live_discovery(&state, &tenant, healthy).await,
        healthy_before
    );
    for channel in [too_old, in_flight] {
        assert!(
            !live_discovery(&state, &tenant, channel)
                .await
                .contains_key(&39002),
            "{channel} is outside the window"
        );
    }
}

/// Reads that name no author return only discovery the relay key signed. A
/// channel whose discovery another key signed (a previous relay key, or a
/// backfill run without one) is missing from them. The sweep treats it as
/// missing and republishes every kind under the relay key once its window
/// covers the channel, which the chart's upgrade note relies on.
/// Mutation: make the sweep's probe ignore the signer → RED (the channel
/// counts as present and is never republished). Cap the lookback the relay
/// reads from its setting → RED (the wide sweep misses the channel). Drop
/// the sweep's epoch clamp → RED (a window older than Postgres's earliest
/// timestamp fails the sweep).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_wide_sweep_republishes_discovery_another_key_signed() {
    let state = state().await;
    let tenant = community(&state, "discovery-previous-key").await;
    let owner = Keys::generate();
    let previous = Keys::generate();
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    // Older than the default 72-hour window and older than a year.
    backdate(&state, &tenant, channel, 60 * 24 * 400).await;
    drop_discovery(&state, &tenant, channel, &[39000, 39001, 39002]).await;
    let scope = || buzz_db::Scope::Channel(tenant.community(), channel);
    let record = state.db.get_channel(scope()).await.expect("channel");
    let members = state.db.get_members(scope()).await.expect("members");
    let id = channel.to_string();
    let snapshots: [(u16, Vec<Tag>); 3] = [
        (
            39000,
            buzz_db::channel::group_metadata_tags(&record, &members)
                .into_iter()
                .map(Tag::parse)
                .collect::<Result<_, _>>()
                .expect("metadata tags"),
        ),
        (
            39001,
            buzz_db::channel::group_admins_tags(&id, &record.identity(), &members)
                .expect("admin tags"),
        ),
        (
            39002,
            buzz_db::channel::group_members_tags(&id, Some(&record.identity()), &members)
                .expect("member tags"),
        ),
    ];
    for (kind, tags) in snapshots {
        let event = EventBuilder::new(Kind::Custom(kind), "")
            .tags(tags)
            .sign_with_keys(&previous)
            .expect("sign");
        state
            .db
            .replace_addressable_event(scope(), &event)
            .await
            .expect("store previous-key discovery");
    }
    assert!(live_discovery(&state, &tenant, channel).await.is_empty());

    reconcile_missing_channel_discovery_paged(&state, chrono::Duration::hours(72), 10)
        .await
        .expect("default sweep");
    assert!(
        live_discovery(&state, &tenant, channel).await.is_empty(),
        "the default window does not reach the channel"
    );

    // The operator entry point: the README's wide value, read the way the
    // relay reads BUZZ_DISCOVERY_REPAIR_LOOKBACK_HOURS.
    let wide = lookback(lookback_hours_from_env(Ok("1000000".to_owned())));
    let summary = reconcile_missing_channel_discovery_paged(&state, wide, 10)
        .await
        .expect("wide sweep");
    assert!(summary.repaired >= 1, "{summary:?}");
    let live = live_discovery(&state, &tenant, channel).await;
    assert_eq!(
        live.keys().copied().collect::<Vec<_>>(),
        [39000, 39001, 39002]
    );
    assert_eq!(live[&39002].1, vec![owner.public_key().to_hex()]);
    assert_eq!(
        state.db.get_members(scope()).await.expect("members").len(),
        members.len()
    );

    // Windows that start before Postgres's earliest timestamp, or overflow a
    // duration, clamp to the epoch instead of failing the sweep.
    for hours in [999_999_999, i64::MAX] {
        reconcile_missing_channel_discovery_paged(&state, lookback(hours), 10)
            .await
            .unwrap_or_else(|error| panic!("{hours}-hour sweep: {error}"));
    }
}

/// Strip `channel`'s kind:39000 of its `community` tag, as one signed before
/// the relay added the tag is.
async fn strip_community_tag(state: &AppState, tenant: &TenantContext, channel: Uuid) {
    sqlx::query(
        "UPDATE events SET tags = COALESCE((SELECT jsonb_agg(tag) FROM jsonb_array_elements(tags) tag
                                            WHERE tag->>0 <> 'community'), '[]'::jsonb)
         WHERE community_id = $1 AND channel_id = $2 AND kind = 39000",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .execute(state.db.pool())
    .await
    .expect("strip community tag");
}

/// Rename `channel`'s live kind:39000 `community`, as the kind:39000 of a
/// channel with that name reads: a `name` tag whose value is the string.
async fn name_metadata_community(state: &AppState, tenant: &TenantContext, channel: Uuid) {
    sqlx::query(
        "UPDATE events SET tags = (SELECT jsonb_agg(CASE WHEN tag->>0 = 'name' \
                                         THEN '[\"name\",\"community\"]'::jsonb ELSE tag END) \
                                   FROM jsonb_array_elements(tags) tag) \
         WHERE community_id = $1 AND channel_id = $2 AND kind = 39000 AND deleted_at IS NULL",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .execute(state.db.pool())
    .await
    .expect("name the metadata community");
}

/// `channel`'s `community` tags on its live kind:39000, and that event's id.
async fn community_tags(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
) -> (Vec<String>, Vec<u8>) {
    let tags = group_state_tags(state, tenant, channel, 39000).await;
    let id = live_discovery(state, tenant, channel).await[&39000]
        .0
        .clone();
    let values = tags
        .iter()
        .filter(|tag| tag[0] == "community")
        .map(|tag| tag[1].clone())
        .collect();
    (values, id)
}

/// A kind:39000 signed before the relay added the `community` tag is
/// republished with it by the startup sweep, whatever the channel's age,
/// in every community, across pages, and for a channel with a membership
/// authority too (which still gets no relay roster). A channel that already
/// has the tag is left alone, a deleted channel is not touched, and a second
/// pass finds nothing. The owner then reads the tag over a REQ.
/// Only the kind:39000 is re-signed: the channel's admins and roster events
/// keep their ids. A channel named `community` is matched by its tag, not by
/// the word in its `name` tag, so it is listed and repaired like the rest.
/// Mutations: match the tag by JSONB containment (`tags @> '[["community"]]'`)
/// in the list or in the lock-time check → the channel named `community` is
/// skipped (or re-signed again) → RED; drop the tag test from the sweep's list → the list names the
/// tagged and deleted channels too → RED; make the lock-time check always
/// proceed → the tagged channel is re-signed → RED; re-sign every discovery
/// kind (`emit_group_discovery_events`) → the admins event changes → RED;
/// ignore the cursor's channel, or stop after the first page → the list
/// repeats a row or a later channel stays untagged → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_startup_sweep_adds_the_community_tag_to_old_channel_metadata() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "community-tag-sweep").await;
    let other = community(&state, "community-tag-sweep-other").await;
    let owner = Keys::generate();
    let authority = Keys::generate().public_key().to_hex();

    let old = create_channel(&state, &tenant, &owner, &[]).await;
    backdate(&state, &tenant, old, 60 * 24 * 400).await;
    let recent = create_channel(&state, &tenant, &owner, &[]).await;
    // A legacy channel named `community`: its kind:39000 holds the string in a
    // `name` tag, which is not a `community` tag.
    let named = create_channel(&state, &tenant, &owner, &[]).await;
    let sealed = create_channel(
        &state,
        &tenant,
        &owner,
        &[
            &["visibility", "private"],
            &["membership_authority", &authority],
        ],
    )
    .await;
    let elsewhere = create_channel(&state, &other, &owner, &[]).await;
    let healthy = create_channel(&state, &tenant, &owner, &[]).await;
    let deleted = create_channel(&state, &tenant, &owner, &[]).await;
    for (tenant, channel) in [
        (&tenant, old),
        (&tenant, recent),
        (&tenant, named),
        (&tenant, sealed),
        (&other, elsewhere),
        (&tenant, deleted),
    ] {
        strip_community_tag(&state, tenant, channel).await;
    }
    name_metadata_community(&state, &tenant, named).await;
    sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(deleted)
        .execute(state.db.pool())
        .await
        .expect("delete a channel");
    let healthy_before = community_tags(&state, &tenant, healthy).await;
    // Every other discovery event of the stale channels, which the pass must
    // leave as it is.
    let mut others_before = Vec::new();
    for (tenant, channel) in [
        (&tenant, old),
        (&tenant, recent),
        (&tenant, named),
        (&tenant, sealed),
        (&other, elsewhere),
    ] {
        let mut live = live_discovery(&state, tenant, channel).await;
        live.remove(&39000);
        others_before.push(live);
    }
    let deleted_before = community_tags(&state, &tenant, deleted).await;
    for (tenant, channel) in [
        (&tenant, old),
        (&tenant, recent),
        (&tenant, named),
        (&tenant, sealed),
        (&other, elsewhere),
    ] {
        assert!(community_tags(&state, tenant, channel).await.0.is_empty());
    }

    // The list names exactly the stale channels of these communities, once
    // each, a row at a time: not a tagged channel, not a deleted one.
    let relay = state.relay_keypair.public_key().to_bytes();
    let mut listed = Vec::new();
    let mut cursor = None;
    loop {
        let page = state
            .db
            .list_channels_with_untagged_metadata(buzz_db::Scope::Fleet, &relay, cursor, 1)
            .await
            .expect("list");
        assert!(listed.len() < 10_000, "the cursor does not advance");
        let Some(last) = page.last() else { break };
        cursor = Some((last.community_id, last.channel_id));
        listed.extend(page.into_iter().map(|row| row.channel_id));
    }
    let mut ours: Vec<Uuid> = listed
        .iter()
        .copied()
        .filter(|channel| {
            [old, recent, named, sealed, elsewhere, healthy, deleted].contains(channel)
        })
        .collect();
    ours.sort();
    let mut expected = vec![old, recent, named, sealed, elsewhere];
    expected.sort();
    assert_eq!(ours, expected);

    let summary = reconcile_untagged_channel_metadata_paged(&state, 1)
        .await
        .expect("sweep");
    assert!(summary.repaired >= 5 && summary.failed == 0, "{summary:?}");

    for (tenant, channel) in [
        (&tenant, old),
        (&tenant, recent),
        (&tenant, named),
        (&tenant, sealed),
        (&other, elsewhere),
    ] {
        let (values, id) = community_tags(&state, tenant, channel).await;
        assert_eq!(
            values,
            vec![tenant.community().as_uuid().to_string()],
            "{channel}"
        );
        // The owner reads that event.
        let read = req_event_ids(
            &state,
            tenant,
            &owner,
            serde_json::json!({"kinds": [39000], "#d": [channel.to_string()]}),
        )
        .await;
        assert_eq!(read, vec![hex::encode(id)], "{channel}");
    }
    // Only the kind:39000 was re-signed: the admins and the relay's roster
    // (an authority channel has none) are the same events as before.
    for ((tenant, channel), before) in [
        (&tenant, old),
        (&tenant, recent),
        (&tenant, named),
        (&tenant, sealed),
        (&other, elsewhere),
    ]
    .into_iter()
    .zip(others_before)
    {
        let mut live = live_discovery(&state, tenant, channel).await;
        assert!(live.remove(&39000).is_some());
        assert_eq!(live, before, "{channel}");
    }
    // The check is made behind the lock, so a channel that has the tag is not
    // re-signed even when a caller asks.
    assert!(
        !super::side_effects::republish_untagged_group_metadata(&tenant, &state, healthy)
            .await
            .expect("republish a tagged channel")
    );
    assert_eq!(
        community_tags(&state, &tenant, healthy).await,
        healthy_before
    );
    assert_eq!(
        community_tags(&state, &tenant, deleted).await,
        deleted_before
    );
    assert!(
        !live_discovery(&state, &tenant, sealed)
            .await
            .contains_key(&39002),
        "an authority channel still gets no relay roster"
    );
    assert_eq!(
        group_state_tags(&state, &tenant, sealed, 39000)
            .await
            .iter()
            .filter(|tag| tag[0] == "membership_authority")
            .count(),
        1
    );

    let again = reconcile_untagged_channel_metadata_paged(&state, 1)
        .await
        .expect("second sweep");
    assert_eq!(again.repaired, 0, "{again:?}");
}

/// With the flag on, a create that names a membership authority is refused
/// while the community has a kind:39000 without the `community` tag, whoever
/// wrote it (a replica of an older release can, until it drains), and accepted
/// once the repair has re-signed it. An ordinary create is never held up, and
/// another community's untagged row doesn't count.
/// Mutation: drop the `require_repaired_metadata` call from the create path →
/// the first refusal goes RED; read the existence test as always false (drop
/// the `NOT EXISTS`) → the accept-after-repair half goes RED; drop the
/// `community_id` bound from the query → the other community's row blocks it
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn authority_creation_waits_for_the_metadata_repair() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-creation-repair").await;
    let other = community(&state, "authority-creation-repair-other").await;
    let creator = Keys::generate();
    let authority = Keys::generate().public_key().to_hex();
    let create_with_authority = |tenant: TenantContext| {
        let (state, creator, authority) = (state.clone(), creator.clone(), authority.clone());
        async move {
            let id = Uuid::new_v4().to_string();
            let name = format!("sealed-{}", &id[..8]);
            super::membership_authority_postgres_tests::try_publish(
                &state,
                &tenant,
                &creator,
                9007,
                &[
                    &["h", &id],
                    &["name", &name],
                    &["membership_authority", &authority],
                ],
            )
            .await
        }
    };

    // Clean: accepted. (Its own metadata carries the tag.)
    create_with_authority(tenant.clone())
        .await
        .expect("a clean community takes an authority channel");

    // A kind:39000 written without the tag, as an old replica would.
    let ordinary = create_channel(&state, &tenant, &creator, &[]).await;
    strip_community_tag(&state, &tenant, ordinary).await;
    let refused = create_with_authority(tenant.clone()).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|message| message.contains("repair")),
        "{refused:?}"
    );
    // An ordinary create is not held up, and neither is another community.
    create_channel(&state, &tenant, &creator, &[]).await;
    create_with_authority(other.clone())
        .await
        .expect("another community has no untagged row");

    // The repair re-signs it, and creation is accepted again.
    let summary = reconcile_untagged_channel_metadata_paged(&state, 100)
        .await
        .expect("repair");
    assert!(summary.repaired >= 1 && summary.failed == 0, "{summary:?}");
    create_with_authority(tenant.clone())
        .await
        .expect("accepted once the repair has run");
}
