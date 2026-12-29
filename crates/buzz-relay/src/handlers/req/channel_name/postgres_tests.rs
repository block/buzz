//! Exercise the wire request, auth gates, writer query and signed response.
use std::sync::Arc;

use buzz_core::{
    channel_lookup::{filter, AMBIGUOUS, NOT_FOUND},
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
    confirm: Option<Uuid>,
    allowed: Option<Vec<Uuid>>,
) -> Result<Event, String> {
    let (conn, mut rx) = test_conn(tenant, &Keys::generate());
    if let AuthState::Authenticated(ctx) = &mut *conn.auth_state.lock().unwrap() {
        ctx.channel_ids = allowed;
    }
    let request = json!([
        "REQ",
        "lookup",
        filter(name, state.relay_keypair.public_key(), confirm)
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
async fn channel_name_lookup_requires_authentication_and_read_scope() {
    let state = state().await;
    let tenant = community(&state, "auth").await;
    let owner = Keys::generate();
    let id = create_channel(&state, &tenant, &owner, &[]).await;
    let name = format!("group-state-{}", id.simple());
    for reason in [
        "auth-required: not authenticated",
        "restricted: insufficient scope",
    ] {
        let (conn, mut rx) = test_conn(&tenant, &owner);
        if reason.starts_with("auth-required") {
            *conn.auth_state.lock().unwrap() = AuthState::Failed;
        } else if let AuthState::Authenticated(ctx) = &mut *conn.auth_state.lock().unwrap() {
            ctx.scopes = vec![buzz_auth::Scope::MessagesWrite];
        }
        handle_req(
            "lookup".into(),
            vec![filter(&name, state.relay_keypair.public_key(), None)],
            vec![None],
            conn,
            state.clone(),
        )
        .await;
        let mut frame =
            || serde_json::from_str::<Value>(rx.try_recv().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(frame()[0], "NOTICE");
        assert_eq!(frame(), json!(["CLOSED", "lookup", reason]));
        assert!(rx.try_recv().is_err());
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
        let found = lookup(&state, &tenant, &name.to_uppercase(), None, None)
            .await
            .unwrap();
        assert_eq!(found.id.to_hex(), expected);
        assert_eq!(
            lookup(&state, &tenant, &name, Some(id), Some(vec![id])).await,
            Ok(found)
        );
        assert_eq!(
            lookup(&state, &tenant, &name, Some(Uuid::new_v4()), None).await,
            miss
        );
        assert_eq!(
            lookup(&state, &tenant, &name, None, Some(vec![])).await,
            miss
        );
        assert_eq!(lookup(&state, &other, &name, None, None).await, miss);
        assert_eq!(
            lookup(&state, &tenant, "group-state-%", None, None).await,
            miss
        );
        edit_channel(&state, &tenant, &owner, id, &[&["archived", "true"]])
            .await
            .unwrap();
        assert_eq!(lookup(&state, &tenant, &name, None, None).await, miss);
    }
    for flag in [
        ["visibility", "private"],
        ["unlisted", "true"],
        ["admin_adds", "true"],
        ["channel_type", "system"],
    ] {
        let id = create_channel(&state, &tenant, &owner, &[&flag]).await;
        let name = format!("group-state-{}", id.simple());
        assert_eq!(
            lookup(&state, &tenant, &name, None, None).await,
            miss,
            "{flag:?}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn channel_name_lookup_distinguishes_unpublished_metadata_and_ambiguity() {
    let state = state().await;
    let tenant = community(&state, "pending").await;
    let owner = Keys::generate();
    let first = create_channel(&state, &tenant, &owner, &[]).await;
    let name = format!("group-state-{}", first.simple());
    // The row changes before its relay-signed metadata is published.
    sqlx::query("UPDATE channels SET name='renamed' WHERE community_id=$1 AND id=$2")
        .bind(tenant.community().as_uuid())
        .bind(first)
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(
        lookup(&state, &tenant, "renamed", None, None).await,
        Err(DATABASE_ERROR_CLOSED.into())
    );
    assert_eq!(
        lookup(&state, &tenant, &name, None, None).await,
        Err(NOT_FOUND.into())
    );

    let second = create_channel(&state, &tenant, &owner, &[]).await;
    edit_channel(&state, &tenant, &owner, second, &[&["name", &name]])
        .await
        .unwrap();
    // Model a pre-index directory on just this connection. Both events
    // are genuine relay signatures. Never drop the database's index.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&crate::test_support::database_url())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TEMP TABLE channels AS SELECT * FROM public.channels WHERE community_id=$1",
    )
    .bind(tenant.community().as_uuid())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE pg_temp.channels SET name=$1 WHERE community_id=$2 AND id=$3")
        .bind(&name)
        .bind(tenant.community().as_uuid())
        .bind(first)
        .execute(&pool)
        .await
        .unwrap();
    let mut legacy = (*state).clone();
    legacy.db = buzz_db::Db::from_pool(pool);
    assert_eq!(
        lookup(&Arc::new(legacy), &tenant, &name, None, None).await,
        Err(AMBIGUOUS.into())
    );
    sqlx::query("DELETE FROM events WHERE community_id=$1 AND channel_id=$2 AND kind=39000")
        .bind(tenant.community().as_uuid())
        .bind(second)
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(
        lookup(&state, &tenant, &name, None, None).await,
        Err(DATABASE_ERROR_CLOSED.into())
    );
    sqlx::query("UPDATE channels SET deleted_at=now() WHERE community_id=$1 AND id=$2")
        .bind(tenant.community().as_uuid())
        .bind(second)
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(
        lookup(&state, &tenant, &name, None, None).await,
        Err(NOT_FOUND.into())
    );
}
