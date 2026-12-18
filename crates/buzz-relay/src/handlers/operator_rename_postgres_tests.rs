//! Postgres tests for a relay operator's kind:9002 rename under each signer
//! mode, over WebSocket and HTTP ingestion. Each test owns a scratch
//! database: the signer mode is deployment-wide.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{community, create_channel, http_auth};
use crate::handlers::ingest::{ingest_event, IngestAuth, IngestError};
use crate::state::AppState;
use crate::test_support::{database_url, with_database, ScratchDatabase};

pub(crate) async fn scratch_state(prefix: &str) -> (Arc<AppState>, ScratchDatabase) {
    let scratch = ScratchDatabase::migrated(prefix).await;
    let state = crate::state::tests::test_state_with_database_url_and_pool_options(
        &with_database(&database_url(), scratch.name()),
        sqlx::postgres::PgPoolOptions::new(),
    )
    .await;
    (state, scratch)
}

pub(crate) async fn set_signer_mode(state: &AppState, signers: i16) {
    sqlx::query(
        "INSERT INTO operator_signer_mode (signers, command_id) VALUES ($1, gen_random_uuid()) \
         ON CONFLICT (singleton) DO UPDATE SET signers = EXCLUDED.signers",
    )
    .bind(signers)
    .execute(state.db.pool())
    .await
    .expect("set signer mode");
}

pub(crate) async fn grant_operator(state: &AppState, keys: &Keys) {
    state
        .db
        .control_plane()
        .upsert_relay_operator(
            &keys.public_key().to_bytes(),
            "operator",
            &keys.public_key().to_bytes(),
            true,
        )
        .await
        .expect("grant operator");
}

fn ws_auth(keys: &Keys) -> IngestAuth {
    IngestAuth::Nip42 {
        pubkey: keys.public_key(),
        scopes: buzz_auth::Scope::all_known(),
        channel_ids: None,
        conn_id: Uuid::new_v4(),
        issuer: None,
    }
}

fn rename_event(keys: &Keys, channel: Uuid, name: &str) -> Event {
    EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["name", name]).unwrap(),
        ])
        .sign_with_keys(keys)
        .expect("sign 9002")
}

async fn channel_name(state: &AppState, tenant: &TenantContext, channel: Uuid) -> String {
    state
        .db
        .get_channel(buzz_db::Scope::Channel(tenant.community(), channel))
        .await
        .expect("channel")
        .name
}

async fn archive(state: &AppState, tenant: &TenantContext, channel: Uuid) {
    state
        .db
        .archive_channel(buzz_db::Scope::Channel(tenant.community(), channel))
        .await
        .expect("archive");
}

async fn expect_refusal(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: Event,
    auth: IngestAuth,
    contains: &str,
) {
    match ingest_event(state, tenant, event, auth).await {
        Err(IngestError::Rejected(message)) => {
            assert!(message.contains(contains), "{message}")
        }
        Err(other) => panic!("expected a refusal, got {other:?}"),
        Ok(result) if !result.accepted => {
            assert!(result.message.contains(contains), "{}", result.message)
        }
        Ok(result) => panic!("expected a refusal, got {:?}", result.message),
    }
}

async fn expect_accepted(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    event: Event,
    auth: IngestAuth,
) {
    let result = ingest_event(state, tenant, event, auth)
        .await
        .unwrap_or_else(|error| panic!("rename: {error:?}"));
    assert!(result.accepted, "{}", result.message);
}

/// With two signers an operator who is also the channel's admin renames an
/// active channel as any admin does, but not an archived listed one; an
/// operator without channel authority renames nothing. Both transports.
/// Mutation: drop the mode check in `operator_may_rename` or in
/// `apply_channel_metadata_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn with_two_signers_an_operator_renames_only_as_a_channel_admin() {
    let (state, _scratch) = scratch_state("rename_mode2").await;
    let tenant = community(&state, "rename-mode2").await;
    let admin_operator = Keys::generate();
    let operator = Keys::generate();
    grant_operator(&state, &admin_operator).await;
    grant_operator(&state, &operator).await;
    set_signer_mode(&state, 2).await;

    for (transport, auth) in [
        ("http", http_auth as fn(&Keys) -> IngestAuth),
        ("ws", ws_auth),
    ] {
        let channel = create_channel(&state, &tenant, &admin_operator, &[]).await;
        let name = format!("{transport}-admin-renamed");
        expect_accepted(
            &state,
            &tenant,
            rename_event(&admin_operator, channel, &name),
            auth(&admin_operator),
        )
        .await;
        assert_eq!(channel_name(&state, &tenant, channel).await, name);

        expect_refusal(
            &state,
            &tenant,
            rename_event(&operator, channel, &format!("{transport}-by-operator")),
            auth(&operator),
            "not authorized",
        )
        .await;

        archive(&state, &tenant, channel).await;
        expect_refusal(
            &state,
            &tenant,
            rename_event(&admin_operator, channel, &format!("{transport}-archived")),
            auth(&admin_operator),
            "archived",
        )
        .await;
        expect_refusal(
            &state,
            &tenant,
            rename_event(&operator, channel, &format!("{transport}-archived-2")),
            auth(&operator),
            "not authorized",
        )
        .await;
        assert_eq!(channel_name(&state, &tenant, channel).await, name);
    }
}

/// The store reads the mode under its lock: an operator rename validated
/// while the deployment had one signer is refused once it has two, when the
/// operator lacks channel authority.
/// Mutation: drop the mode check in `apply_channel_metadata_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_store_refuses_an_operator_rename_with_two_signers() {
    let (state, _scratch) = scratch_state("rename_mode2_store").await;
    let tenant = community(&state, "rename-mode2-store").await;
    let owner = Keys::generate();
    let operator = Keys::generate();
    grant_operator(&state, &operator).await;
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    set_signer_mode(&state, 2).await;
    let edit = buzz_db::channel::ChannelMetadataEdit {
        columns: buzz_db::channel::ChannelUpdate {
            name: Some("raced".into()),
            ..Default::default()
        },
        operator_rename: true,
        ..Default::default()
    };
    let error = state
        .db
        .apply_channel_metadata_event(
            buzz_db::Scope::Channel(tenant.community(), channel),
            &rename_event(&operator, channel, "raced"),
            edit,
            &[],
        )
        .await
        .err()
        .expect("refused");
    assert!(
        error
            .to_string()
            .contains(buzz_db::channel::OPERATOR_RENAME_NEEDS_COMMAND),
        "{error}"
    );
}

/// With one signer nothing changes: an operator without channel authority
/// renames an active or archived listed channel over either transport.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn with_one_signer_an_operator_renames_a_listed_channel() {
    let (state, _scratch) = scratch_state("rename_mode1").await;
    let tenant = community(&state, "rename-mode1").await;
    let owner = Keys::generate();
    let operator = Keys::generate();
    grant_operator(&state, &operator).await;
    set_signer_mode(&state, 1).await;

    for (transport, auth) in [
        ("http", http_auth as fn(&Keys) -> IngestAuth),
        ("ws", ws_auth),
    ] {
        let channel = create_channel(&state, &tenant, &owner, &[]).await;
        let active = format!("{transport}-active");
        expect_accepted(
            &state,
            &tenant,
            rename_event(&operator, channel, &active),
            auth(&operator),
        )
        .await;
        assert_eq!(channel_name(&state, &tenant, channel).await, active);
        archive(&state, &tenant, channel).await;
        let archived = format!("{transport}-archived");
        expect_accepted(
            &state,
            &tenant,
            rename_event(&operator, channel, &archived),
            auth(&operator),
        )
        .await;
        assert_eq!(channel_name(&state, &tenant, channel).await, archived);
    }
}
