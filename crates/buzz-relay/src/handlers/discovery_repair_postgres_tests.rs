//! Postgres-backed tests for republishing channel discovery events (kinds
//! 39000–39002) that a failed post-commit emission left missing.

use std::collections::BTreeMap;
use std::sync::Arc;

use buzz_core::TenantContext;
use buzz_db::{channel::ChannelUpdate, Scope};
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::discovery_repair::{
    lookback, lookback_hours_from_env, reconcile_missing_channel_discovery_paged,
    reconcile_startup_windows,
};
use super::group_state_postgres_tests::{
    community, create_channel, group_state_tags, http_auth, state,
};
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
        "UPDATE channels SET created_at = NOW() - make_interval(mins => $3),
                         updated_at = NOW() - make_interval(mins => $3)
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

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_sweep_repairs_official_labels_after_marking_and_unmarking() {
    let state = state().await;
    let tenant = community(&state, "discovery-official-sweep").await;
    let owner = Keys::generate();
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    backdate(&state, &tenant, channel, 60).await;
    let labels = [
        vec!["L".to_owned(), "buzz.community".to_owned()],
        vec![
            "l".to_owned(),
            "official".to_owned(),
            "buzz.community".to_owned(),
        ],
    ];
    for official in [true, false] {
        // Commit the metadata change with the previous discovery events still
        // present, as if the post-commit emission did not run.
        state
            .db
            .update_channel(
                Scope::Channel(tenant.community(), channel),
                ChannelUpdate {
                    official: Some(official),
                    ..Default::default()
                },
                owner.public_key().to_bytes().as_slice(),
            )
            .await
            .expect("change designation");
        let before = live_discovery(&state, &tenant, channel).await;
        assert_eq!(before.len(), 3);
        let tags = group_state_tags(&state, &tenant, channel, 39000).await;
        for label in &labels {
            assert_eq!(tags.contains(label), !official);
        }
        reconcile_missing_channel_discovery_paged(&state, chrono::Duration::minutes(30), 1)
            .await
            .expect("sweep during edit grace period");
        assert_eq!(live_discovery(&state, &tenant, channel).await, before);
        sqlx::query(
            "UPDATE channels SET updated_at = NOW() - INTERVAL '10 minutes'
             WHERE community_id = $1 AND id = $2",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .execute(state.db.pool())
        .await
        .expect("backdate the edit past the in-flight grace period");
        reconcile_missing_channel_discovery_paged(&state, chrono::Duration::minutes(30), 1)
            .await
            .expect("sweep");
        let tags = group_state_tags(&state, &tenant, channel, 39000).await;
        for label in &labels {
            assert_eq!(tags.contains(label), official);
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_sweep_repairs_official_labels_after_archive_transitions() {
    let state = state().await;
    let tenant = community(&state, "discovery-archive-sweep").await;
    let owner = Keys::generate();
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let community_id = tenant.community();
    state
        .db
        .update_channel(
            Scope::Channel(community_id, channel),
            ChannelUpdate {
                official: Some(true),
                ..Default::default()
            },
            owner.public_key().to_bytes().as_slice(),
        )
        .await
        .expect("mark channel Official");
    super::side_effects::emit_group_discovery_events(&tenant, &state, channel)
        .await
        .expect("publish the initial Official label");
    let label = vec![
        "l".to_owned(),
        "official".to_owned(),
        "buzz.community".to_owned(),
    ];

    for (archived, expired) in [(true, false), (false, false), (true, true)] {
        backdate(&state, &tenant, channel, 60).await;
        // Leave the previous discovery event stored across each committed transition.
        if expired {
            sqlx::query(
                "UPDATE channels SET ttl_seconds = 60, ttl_deadline = NOW() - INTERVAL '1 second'
                 WHERE community_id = $1 AND id = $2",
            )
            .bind(community_id.as_uuid())
            .bind(channel)
            .execute(state.db.pool())
            .await
            .expect("expire the channel");
            let reaped = state
                .db
                .reap_expired_ephemeral_channels(Scope::Fleet)
                .await
                .expect("reap");
            assert!(reaped.iter().any(|event| event.channel_id == channel));
        } else if archived {
            state
                .db
                .archive_channel(Scope::Channel(community_id, channel))
                .await
                .expect("archive");
        } else {
            state
                .db
                .unarchive_channel(Scope::Channel(community_id, channel))
                .await
                .expect("restore");
        }
        let tags = group_state_tags(&state, &tenant, channel, 39000).await;
        assert_eq!(tags.contains(&label), archived);

        sqlx::query(
            "UPDATE channels SET updated_at = updated_at - INTERVAL '2 minutes'
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community_id.as_uuid())
        .bind(channel)
        .execute(state.db.pool())
        .await
        .expect("advance past the edit grace period");
        reconcile_missing_channel_discovery_paged(&state, chrono::Duration::minutes(30), 1)
            .await
            .expect("sweep");
        let tags = group_state_tags(&state, &tenant, channel, 39000).await;
        assert_eq!(tags.contains(&label), !archived);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn startup_repair_revisits_only_the_skipped_edit_window() {
    let state = state().await;
    let tenant = community(&state, "discovery-startup-grace").await;
    let owner = Keys::generate();
    let marked = create_channel(&state, &tenant, &owner, &[]).await;
    let unmarked = create_channel(&state, &tenant, &owner, &[]).await;
    let archived = create_channel(&state, &tenant, &owner, &[]).await;
    let older = create_channel(&state, &tenant, &owner, &[]).await;
    let newer = create_channel(&state, &tenant, &owner, &[]).await;

    let set_official = |channel, official| {
        let state = &state;
        let sender = owner.public_key().to_bytes();
        let community_id = tenant.community();
        async move {
            state
                .db
                .update_channel(
                    Scope::Channel(community_id, channel),
                    ChannelUpdate {
                        official: Some(official),
                        ..Default::default()
                    },
                    &sender,
                )
                .await
                .expect("change designation");
        }
    };
    for channel in [unmarked, archived] {
        set_official(channel, true).await;
        super::side_effects::emit_group_discovery_events(&tenant, &state, channel)
            .await
            .expect("publish Official metadata");
    }
    set_official(marked, true).await;
    set_official(unmarked, false).await;
    state
        .db
        .archive_channel(Scope::Channel(tenant.community(), archived))
        .await
        .expect("archive the Official channel");
    backdate(&state, &tenant, older, 10).await;
    let label = vec![
        "l".to_owned(),
        "official".to_owned(),
        "buzz.community".to_owned(),
    ];
    let has_label = |channel| {
        let state = &state;
        let tenant = &tenant;
        let label = &label;
        async move {
            group_state_tags(state, tenant, channel, 39000)
                .await
                .contains(label)
        }
    };

    let started_at = chrono::Utc::now();
    let skipped = [marked, unmarked, archived];
    let mut before = Vec::new();
    for channel in skipped {
        before.push(live_discovery(&state, &tenant, channel).await);
    }
    reconcile_startup_windows(&state, started_at, chrono::Duration::minutes(30), async {
        for (channel, previous) in skipped.into_iter().zip(before) {
            assert_eq!(live_discovery(&state, &tenant, channel).await, previous);
        }
        // Gaps outside the skipped window must stay outside the delayed pass.
        drop_discovery(&state, &tenant, older, &[39002]).await;
        set_official(newer, true).await;
    })
    .await
    .expect("startup repair");

    assert!(has_label(marked).await);
    assert!(!has_label(unmarked).await);
    assert!(!has_label(archived).await);
    assert!(!has_label(newer).await);
    assert!(!live_discovery(&state, &tenant, older)
        .await
        .contains_key(&39002));
}
