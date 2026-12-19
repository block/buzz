//! The all-zero channel id marks channel-less rows, so ingest refuses an
//! event that names it in an `h` tag before anything is stored.

use buzz_db::Scope;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::http_auth;
use super::ingest::{check_scheduled_message, ingest_event, is_global_only_kind, IngestError};
use super::system_channel_postgres_tests::fixture;

const REFUSAL: &str = "invalid: channel ID is reserved";
const IMPORT_TAG_REFUSAL: &str = "invalid: import provenance tag is reserved";

/// Driving `ingest_event` with a nil `h` tag must refuse with the named
/// message and store nothing, for a kind that requires a channel and for one
/// that is global-only (whose `h` tag ingest would otherwise discard), alone or
/// after a real channel tag. The same global-only kind with no `h` tag still
/// succeeds. Dropping `reject_home_id_h_tag` fails the refusals.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn nil_h_tag_is_refused_before_any_store_write() {
    let f = fixture().await;
    let keys = Keys::generate();
    let nil = Uuid::nil().to_string();
    let real = Uuid::new_v4().to_string();
    assert!(is_global_only_kind(1), "kind 1 is the global-only case");

    for (kind, label, tags) in [
        (
            9u16,
            "channel kind, nil only",
            vec![vec!["h", nil.as_str()]],
        ),
        (
            9,
            "channel kind, nil after a channel tag",
            vec![vec!["h", real.as_str()], vec!["h", nil.as_str()]],
        ),
        (
            1,
            "global-only kind, nil only",
            vec![vec!["h", nil.as_str()]],
        ),
        (
            1,
            "global-only kind, nil after a channel tag",
            vec![vec!["h", real.as_str()], vec!["h", nil.as_str()]],
        ),
    ] {
        let tags: Vec<Tag> = tags
            .into_iter()
            .map(|tag| Tag::parse(tag).expect("tag"))
            .collect();
        let event = EventBuilder::new(Kind::Custom(kind), label)
            .tags(tags)
            .sign_with_keys(&keys)
            .expect("sign");
        let id = event.id;

        match ingest_event(&f.state, &f.tenant, event, http_auth(&keys)).await {
            Err(IngestError::Rejected(message)) => assert_eq!(message, REFUSAL, "{label}"),
            Err(other) => panic!("{label}: expected a rejection, got {other:?}"),
            Ok(result) => panic!("{label}: accepted={} {}", result.accepted, result.message),
        }
        assert!(
            f.state
                .db
                .get_event_by_id(Scope::Community(f.tenant.community()), &id.to_bytes())
                .await
                .expect("lookup")
                .is_none(),
            "{label}: a refused event must not be stored"
        );
    }

    // Control: the same global-only kind with no channel tag is accepted and
    // stored as a home (channel-less) event.
    let untagged = EventBuilder::new(Kind::Custom(1), "untagged home control")
        .sign_with_keys(&keys)
        .expect("sign");
    let id = untagged.id;
    let result = ingest_event(&f.state, &f.tenant, untagged, http_auth(&keys))
        .await
        .unwrap_or_else(|error| panic!("untagged control: {error:?}"));
    assert!(result.accepted, "untagged control: {}", result.message);
    assert!(f
        .state
        .db
        .get_event_by_id(Scope::Community(f.tenant.community()), &id.to_bytes())
        .await
        .expect("lookup")
        .is_some());
}

/// Ordinary signed events carrying `buzz:import-source` (or any `buzz:import-*`
/// tag) must be refused by non-import admission — both live (`ingest_event`)
/// and scheduled (`check_scheduled_message`) — even when
/// `BUZZ_CHANNEL_IMPORT_ENABLED=false`, and store nothing.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn reserved_import_tag_is_refused_for_live_and_scheduled_events() {
    let f = fixture().await;
    assert!(
        !f.state.config.channel_import.enabled,
        "reserved tag refusal must apply even when channel import is disabled"
    );
    let keys = Keys::generate();
    let real_channel = Uuid::new_v4().to_string();

    for (kind, label, tags) in [
        (
            9u16,
            "live channel message with buzz:import-source",
            vec![
                vec!["h", real_channel.as_str()],
                vec![buzz_core::attention::IMPORT_SOURCE_TAG, "slack"],
            ],
        ),
        (
            1,
            "live global event with buzz:import-source",
            vec![vec![buzz_core::attention::IMPORT_SOURCE_TAG, "slack"]],
        ),
        (
            9,
            "live channel message with buzz:import-id",
            vec![
                vec!["h", real_channel.as_str()],
                vec!["buzz:import-id", "1700000000.000100"],
            ],
        ),
    ] {
        let tags: Vec<Tag> = tags
            .into_iter()
            .map(|tag| Tag::parse(tag).expect("tag"))
            .collect();
        let event = EventBuilder::new(Kind::Custom(kind), label)
            .tags(tags)
            .sign_with_keys(&keys)
            .expect("sign");
        let id = event.id;

        match ingest_event(&f.state, &f.tenant, event, http_auth(&keys)).await {
            Err(IngestError::Rejected(message)) => {
                assert_eq!(message, IMPORT_TAG_REFUSAL, "{label}")
            }
            Err(other) => panic!("{label}: expected a rejection, got {other:?}"),
            Ok(result) => panic!("{label}: accepted={} {}", result.accepted, result.message),
        }
        assert!(
            f.state
                .db
                .get_event_by_id(Scope::Community(f.tenant.community()), &id.to_bytes())
                .await
                .expect("lookup")
                .is_none(),
            "{label}: a refused event must not be stored"
        );
    }

    // Scheduled message admission (`IngestMode::ScheduledCheck`) must also
    // refuse an inner signed event carrying `buzz:import-source`.
    let scheduled_inner = EventBuilder::new(Kind::Custom(9), "scheduled forged import")
        .tags([
            Tag::parse(["h", real_channel.as_str()]).expect("h"),
            Tag::parse([buzz_core::attention::IMPORT_SOURCE_TAG, "slack"]).expect("import"),
        ])
        .sign_with_keys(&keys)
        .expect("sign");
    let sched_id = scheduled_inner.id;
    match check_scheduled_message(
        &f.state,
        &f.state.tracer,
        &f.tenant,
        scheduled_inner,
        http_auth(&keys),
    )
    .await
    {
        Err(IngestError::Rejected(message)) => assert_eq!(message, IMPORT_TAG_REFUSAL),
        Err(other) => panic!("scheduled check: expected rejection, got {other:?}"),
        Ok(()) => panic!("scheduled check unexpectedly accepted reserved import tag"),
    }
    assert!(f
        .state
        .db
        .get_event_by_id(Scope::Community(f.tenant.community()), &sched_id.to_bytes())
        .await
        .expect("lookup")
        .is_none());
}
