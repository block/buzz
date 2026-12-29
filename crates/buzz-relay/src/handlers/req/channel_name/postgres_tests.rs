//! Exercise the wire request, writer query and signed response.
use std::sync::Arc;

use buzz_core::{
    channel_lookup::{filter, NOT_FOUND},
    TenantContext,
};
use nostr::{Event, Keys};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::connection::AuthState;
use crate::handlers::group_state_postgres_tests::{
    community, create_channel, edit_channel, metadata_event_id, state, test_conn,
};
use crate::handlers::req::{handle_req, DATABASE_ERROR_CLOSED};
use crate::protocol::ClientMessage;
use crate::state::AppState;

async fn lookup(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    name: &str,
    allowed: Option<Vec<Uuid>>,
) -> Result<Event, String> {
    let (conn, mut rx) = test_conn(tenant, &Keys::generate());
    if let AuthState::Authenticated(ctx) = &mut *conn.auth_state.lock().unwrap() {
        ctx.channel_ids = allowed;
    }
    let request = json!([
        "REQ",
        "lookup",
        filter(name, state.relay_keypair.public_key())
    ]);
    let ClientMessage::Req {
        sub_id,
        filters,
        before_ids,
    } = ClientMessage::parse(&request.to_string()).unwrap()
    else {
        panic!("expected REQ")
    };
    handle_req(sub_id, filters, before_ids, conn.clone(), state.clone()).await;
    assert!(
        conn.subscriptions.lock().await.is_empty(),
        "one-shot request"
    );
    let mut frames = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        frames.push(serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap());
    }
    match frames.as_slice() {
        [closed] if closed[0] == "CLOSED" && closed[1] == "lookup" => {
            Err(closed[2].as_str().unwrap().into())
        }
        [event, eose] => {
            assert_eq!(event[0], "EVENT");
            assert_eq!(event[1], "lookup");
            assert_eq!(*eose, json!(["EOSE", "lookup"]));
            let event: Event = serde_json::from_value(event[2].clone()).unwrap();
            assert_eq!(event.pubkey, state.relay_keypair.public_key());
            event.verify().unwrap();
            Ok(event)
        }
        _ => panic!("unexpected reply {frames:?}"),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn channel_name_lookup_is_exact_scoped_and_current() {
    let state = state().await;
    let tenant = community(&state, "name").await;
    let other = community(&state, "other").await;
    let owner = Keys::generate();
    let miss = Err(NOT_FOUND.to_string());
    for kind in ["stream", "forum"] {
        let id = create_channel(&state, &tenant, &owner, &[&["channel_type", kind]]).await;
        let name = format!("group-state-{}", id.simple());
        let expected = metadata_event_id(&state, &tenant, id).await;
        let found = lookup(&state, &tenant, &name.to_uppercase(), None)
            .await
            .unwrap();
        assert_eq!(found.id.to_hex(), expected);
        assert_eq!(
            lookup(&state, &tenant, &name, Some(vec![id])).await,
            Ok(found)
        );
        assert_eq!(lookup(&state, &tenant, &name, Some(vec![])).await, miss);
        assert_eq!(lookup(&state, &other, &name, None).await, miss);
        assert_eq!(lookup(&state, &tenant, "group-state-%", None).await, miss);
        edit_channel(&state, &tenant, &owner, id, &[&["archived", "true"]])
            .await
            .unwrap();
        assert_eq!(lookup(&state, &tenant, &name, None).await, miss);
    }
    for flag in [
        ["visibility", "private"],
        ["unlisted", "true"],
        ["admin_adds", "true"],
        ["channel_type", "system"],
    ] {
        let id = create_channel(&state, &tenant, &owner, &[&flag]).await;
        let name = format!("group-state-{}", id.simple());
        assert_eq!(lookup(&state, &tenant, &name, None).await, miss, "{flag:?}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn channel_name_lookup_handles_stale_duplicate_and_missing_metadata() {
    let state = state().await;
    let tenant = community(&state, "pending").await;
    let owner = Keys::generate();
    let id = create_channel(&state, &tenant, &owner, &[]).await;
    let name = format!("group-state-{}", id.simple());

    // Duplicate live kind:39000 rows (historical data): newest canonical row wins.
    let newest = metadata_event_id(&state, &tenant, id).await;
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id)
         SELECT community_id, decode(repeat('11', 32), 'hex'), pubkey,
                created_at - INTERVAL '10 seconds', kind, '[]'::jsonb, content, sig, channel_id
         FROM events
         WHERE community_id = $1 AND channel_id = $2 AND kind = 39000 AND deleted_at IS NULL",
    )
    .bind(tenant.community().as_uuid())
    .bind(id)
    .execute(state.db.pool())
    .await
    .unwrap();
    assert_eq!(
        lookup(&state, &tenant, &name, None)
            .await
            .unwrap()
            .id
            .to_hex(),
        newest
    );

    // The channel row changes before its relay-signed metadata is republished.
    sqlx::query("UPDATE channels SET name = 'renamed' WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(id)
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(
        lookup(&state, &tenant, "renamed", None).await,
        Err(DATABASE_ERROR_CLOSED.into())
    );
    assert_eq!(
        lookup(&state, &tenant, &name, None).await,
        Err(NOT_FOUND.into())
    );

    // Missing metadata on a live channel is retryable; a deleted channel is a miss.
    sqlx::query("DELETE FROM events WHERE community_id = $1 AND channel_id = $2 AND kind = 39000")
        .bind(tenant.community().as_uuid())
        .bind(id)
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(
        lookup(&state, &tenant, "renamed", None).await,
        Err(DATABASE_ERROR_CLOSED.into())
    );
    sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(id)
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(
        lookup(&state, &tenant, "renamed", None).await,
        Err(NOT_FOUND.into())
    );
}
