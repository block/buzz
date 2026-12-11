//! `buzz_event_payload_bytes` through the production ingest seam: an
//! accepted event records its content plus tag bytes under its kind and
//! author type, and a refused event records nothing.

use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, create_channel, http_auth};
use crate::handlers::ingest::ingest_event;

fn message(keys: &Keys, channel: Uuid, content: &str) -> nostr::Event {
    EventBuilder::new(Kind::Custom(9), content)
        .tags([Tag::parse(["h", &channel.to_string()]).expect("h tag")])
        .sign_with_keys(keys)
        .expect("sign kind:9")
}

fn line_value(scrape: &str, prefix: &str) -> Option<f64> {
    scrape
        .lines()
        .find(|line| line.starts_with(prefix))
        .and_then(|line| line.rsplit(' ').next())
        .and_then(|value| value.parse().ok())
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn an_accepted_event_records_its_payload_bytes_and_a_refused_one_does_not() {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let tenant = community(&state, "payload-metrics").await;
    let author = Keys::generate();
    let channel = create_channel(&state, &tenant, &author, &[]).await;

    let (recorder, handle) = crate::metrics::readiness_test_recorder();
    let _guard = metrics::set_default_local_recorder(&recorder);

    // 1,000 content bytes, plus "h" and the 36-byte channel id.
    let accepted = ingest_event(
        &state,
        &tenant,
        message(&author, channel, &"x".repeat(1000)),
        http_auth(&author),
    )
    .await
    .expect("ingest kind:9");
    assert!(accepted.accepted, "{}", accepted.message);

    // A channel that does not exist refuses the message.
    let refused = ingest_event(
        &state,
        &tenant,
        message(&author, Uuid::new_v4(), &"y".repeat(5000)),
        http_auth(&author),
    )
    .await;
    assert!(!matches!(&refused, Ok(result) if result.accepted));

    let scrape = handle.render();
    let series = r#"{kind="9",author_type="human""#;
    assert_eq!(
        line_value(&scrape, &format!("buzz_event_payload_bytes_sum{series}")),
        Some(1037.0),
        "{scrape}"
    );
    assert_eq!(
        line_value(&scrape, &format!("buzz_event_payload_bytes_count{series}")),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        line_value(
            &scrape,
            &format!(r#"buzz_event_payload_bytes_bucket{series},le="1024"}}"#)
        ),
        Some(0.0),
        "{scrape}"
    );
    assert_eq!(
        line_value(
            &scrape,
            &format!(r#"buzz_event_payload_bytes_bucket{series},le="4096"}}"#)
        ),
        Some(1.0),
        "{scrape}"
    );
}
