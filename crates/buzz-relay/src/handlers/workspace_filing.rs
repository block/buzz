//! Conditional writes of the encrypted workspace layout share the NIP-33
//! coordinate lock with ordinary desktop writes.
use super::ingest::{parse_canvas_expected_revision, CanvasRevisionSpec, IngestError};
use buzz_core::{CommunityId, StoredEvent};
use buzz_db::replaceable::{ParameterizedReplacePrecondition, ParameterizedReplaceStatus};
use nostr::Event;
use uuid::Uuid;

pub(crate) fn is_conditional_workspace(event: &Event) -> bool {
    event.kind.as_u16() as u32 == buzz_core::kind::KIND_READ_STATE
        && buzz_db::event::extract_d_tag(event).as_deref() == Some("channel-workspaces")
        && event.tags.iter().any(|tag| {
            tag.as_slice()
                .first()
                .is_some_and(|key| key == "expected-revision")
        })
}

pub(super) async fn persist(
    db: &buzz_db::Db,
    community: CommunityId,
    event: &Event,
    channel: Option<Uuid>,
) -> Result<(StoredEvent, bool), IngestError> {
    let Some(CanvasRevisionSpec::Head(expected)) = parse_canvas_expected_revision(event)? else {
        return Err(IngestError::Rejected(
            "invalid: workspace filing requires an existing revision".into(),
        ));
    };
    let internal = |e: buzz_db::DbError| {
        IngestError::Internal(format!("error: workspace write: {}", e.kind()))
    };
    let mut tx = db
        .begin_event_write_transaction(community)
        .await
        .map_err(internal)?;
    // Lock Team then Solo before unified, in the same order on every filing.
    // Ordinary legacy writes take these same NIP-33 locks.
    for (tag_name, team) in [("expected-team", true), ("expected-solo", false)] {
        let mut tags = event
            .tags
            .iter()
            .map(|tag| tag.as_slice())
            .filter(|tag| tag.first().is_some_and(|k| k == tag_name));
        let invalid = || IngestError::Rejected("invalid: malformed workspace dependency".into());
        let Some(tag) = tags.next() else {
            continue;
        };
        let [_, coordinate, revision] = tag else {
            return Err(invalid());
        };
        let valid_coordinate = if team {
            coordinate == "channel-sections"
        } else {
            coordinate.len() <= 2048
                && coordinate.starts_with("buzz-me-kit-v1:")
                && coordinate.ends_with(":groups:me")
        };
        if !valid_coordinate || tags.next().is_some() {
            return Err(invalid());
        }
        let expected = if revision == "-" {
            None
        } else {
            Some(nostr::EventId::from_hex(revision).map_err(|_| invalid())?)
        };
        if !db
            .parameterized_head_matches(&mut tx, event, coordinate, expected.as_ref())
            .await
            .map_err(internal)?
        {
            return Err(IngestError::Rejected(
                "conflict: workspace dependency changed".into(),
            ));
        }
    }
    let result = db
        .replace_parameterized_event_in_transaction(
            &mut tx,
            event,
            "channel-workspaces",
            channel,
            ParameterizedReplacePrecondition::ExpectedRevision(&expected),
        )
        .await
        .map_err(internal)?;
    match result.status {
        ParameterizedReplaceStatus::Inserted => {
            tx.commit().await.map_err(internal)?;
            Ok((result.event, true))
        }
        ParameterizedReplaceStatus::Duplicate => Ok((result.event, false)),
        _ => Err(IngestError::Rejected(
            "conflict: workspace revision changed".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ClientMessage;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    fn workspace(keys: &Keys, base: Option<&Event>, content: &str, ts: u64) -> Event {
        let mut tags = vec![Tag::parse(["d", "channel-workspaces"]).unwrap()];
        if let Some(base) = base {
            tags.push(Tag::parse(["expected-revision", &base.id.to_hex()]).unwrap());
            tags.push(Tag::parse(["expected-team", "channel-sections", "-"]).unwrap());
            tags.push(
                Tag::parse(["expected-solo", "buzz-me-kit-v1:example:groups:me", "-"]).unwrap(),
            );
        }
        EventBuilder::new(Kind::Custom(30078), content)
            .tags(tags)
            .custom_created_at(Timestamp::from(ts))
            .sign_with_keys(keys)
            .unwrap()
    }

    #[test]
    fn workspace_cas_frame_requires_a_conditional_workspace_event() {
        let keys = Keys::generate();
        let base = workspace(&keys, None, "base", 1);
        let parse = |event: &Event| {
            ClientMessage::parse(&serde_json::json!(["WORKSPACE_CAS", event]).to_string())
        };
        assert!(parse(&base).is_err());
        assert!(matches!(
            parse(&workspace(&keys, Some(&base), "move", 2)),
            Ok(ClientMessage::Event(_))
        ));
    }

    mod postgres_tests {
        use super::*;
        use crate::handlers::group_state_postgres_tests::{community, state};
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn workspace_cas_rejects_a_stale_phone_even_with_a_newer_timestamp() {
            let state = state().await;
            let community = community(&state, "filing").await.community();
            let keys = Keys::generate();
            let base = workspace(&keys, None, "base", 1);
            let desktop = workspace(&keys, None, "desktop", 2);
            for event in [&base, &desktop] {
                assert!(
                    state
                        .db
                        .replace_parameterized_event(community, event, "channel-workspaces", None)
                        .await
                        .unwrap()
                        .1
                );
            }
            let stale = workspace(&keys, Some(&base), "phone", 3);
            assert!(
                matches!(persist(&state.db, community, &stale, None).await, Err(IngestError::Rejected(message)) if message.starts_with("conflict:"))
            );
            let rebased = workspace(&keys, Some(&desktop), "desktop + phone", 4);
            assert!(
                persist(&state.db, community, &rebased, None)
                    .await
                    .unwrap()
                    .1
            );
            assert!(
                !persist(&state.db, community, &rebased, None)
                    .await
                    .unwrap()
                    .1
            );
            let team = EventBuilder::new(Kind::Custom(30078), "new legacy layout")
                .tag(Tag::parse(["d", "channel-sections"]).unwrap())
                .sign_with_keys(&keys)
                .unwrap();
            state
                .db
                .replace_parameterized_event(community, &team, "channel-sections", None)
                .await
                .unwrap();
            let stale_import = workspace(&keys, Some(&rebased), "stale legacy import", 5);
            assert!(
                matches!(persist(&state.db, community, &stale_import, None).await,
                Err(IngestError::Rejected(message)) if message == "conflict: workspace dependency changed")
            );
        }
    }
}
