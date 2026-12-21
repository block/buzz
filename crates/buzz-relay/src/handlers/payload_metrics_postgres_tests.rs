//! `buzz_event_payload_bytes` through the production ingest seam: an
//! accepted event records its content plus tag bytes under its kind and
//! author type (human or agent), and a refused event records nothing.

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
    let agent = Keys::generate();
    let agent_hex = agent.public_key().to_hex();
    let channel = create_channel(&state, &tenant, &author, &[&["p", &agent_hex]]).await;
    // The agent's owner is on record, so its writes carry the agent label.
    let scope = buzz_db::Scope::Home(tenant.community());
    let agent_bytes = agent.public_key().to_bytes();
    let owner_bytes = author.public_key().to_bytes();
    for user in [&agent_bytes, &owner_bytes] {
        state
            .db
            .ensure_user(scope.clone(), user)
            .await
            .expect("user");
    }
    assert!(state
        .db
        .set_agent_owner(scope, &agent_bytes, &owner_bytes)
        .await
        .expect("set the owner"));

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
    // 100 content bytes from the agent, plus the same 37 tag bytes.
    let from_agent = ingest_event(
        &state,
        &tenant,
        message(&agent, channel, &"z".repeat(100)),
        http_auth(&agent),
    )
    .await
    .expect("ingest the agent's kind:9");
    assert!(from_agent.accepted, "{}", from_agent.message);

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
    let agent_series = r#"{kind="9",author_type="agent""#;
    for (series, expected) in [("sum", 137.0), ("count", 1.0)] {
        assert_eq!(
            line_value(
                &scrape,
                &format!("buzz_event_payload_bytes_{series}{agent_series}")
            ),
            Some(expected),
            "{scrape}"
        );
    }
}
