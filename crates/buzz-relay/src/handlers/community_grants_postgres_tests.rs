//! Postgres-backed tests for community grants (kind:9034) and the community
//! authority the relay decides again at commit: `community_authority_at_commit`
//! reads the actor's role and grants with a plain read under the
//! membership-list lock, immediately before commit.

use std::sync::Arc;

use buzz_core::community::CommunityGrant;
use buzz_core::TenantContext;
use buzz_db::{event::EventQuery, Scope};
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{community, edit_channel, http_auth, state};
use crate::handlers::ingest::{ingest_event, HttpAuthMethod, IngestAuth, IngestError};
use crate::handlers::relay_admin::handle_relay_admin_event;
use crate::state::AppState;

pub(crate) fn sign(keys: &Keys, kind: u32, tags: Vec<Vec<String>>) -> Event {
    EventBuilder::new(Kind::Custom(kind as u16), "")
        .tags(tags.into_iter().map(|t| Tag::parse(t).expect("tag")))
        .allow_self_tagging()
        .sign_with_keys(keys)
        .expect("sign")
}

pub(crate) fn strs(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_owned()).collect()
}

pub(crate) async fn seed(state: &AppState, tenant: &TenantContext, keys: &Keys, role: &str) {
    state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(tenant.community()),
            &keys.public_key().to_hex(),
            role,
            None,
            &state.relay_keypair,
        )
        .await
        .map(|write| write.outcome)
        .expect("seed member");
    state
        .db
        .ensure_user(
            buzz_db::Scope::Home(tenant.community()),
            keys.public_key().as_bytes(),
        )
        .await
        .expect("ensure user");
}

pub(crate) async fn set_grant(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    target: &Keys,
    grant: &str,
    enabled: bool,
) -> Result<(), String> {
    let event = sign(
        actor,
        buzz_core::kind::RELAY_ADMIN_SET_GRANT,
        vec![
            strs(&["p", &target.public_key().to_hex()]),
            strs(&["grant", grant, if enabled { "true" } else { "false" }]),
        ],
    );
    handle_relay_admin_event(tenant, state, &event)
        .await
        .map_err(|e| format!("{e:?}"))
}

pub(crate) async fn grants(state: &AppState, tenant: &TenantContext, keys: &Keys) -> Vec<String> {
    state
        .db
        .get_relay_member(
            buzz_db::Scope::Home(tenant.community()),
            &keys.public_key().to_hex(),
        )
        .await
        .expect("read member")
        .map(|m| m.grants)
        .unwrap_or_default()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn grant_write_failure_is_reported_as_a_server_error() {
    let state = state().await;
    let tenant = community(&state, "grant-write-failure").await;
    let (admin, member) = (Keys::generate(), Keys::generate());
    seed(&state, &tenant, &admin, "admin").await;
    seed(&state, &tenant, &member, "member").await;

    let suffix = uuid::Uuid::new_v4().simple();
    let community_id = tenant.community();
    let community_uuid = community_id.as_uuid();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION fail_grant_{suffix}() RETURNS trigger AS $$ BEGIN \
           IF NEW.community_id = '{community_uuid}' THEN RAISE EXCEPTION 'grant write unavailable'; END IF; \
           RETURN NEW; END $$ LANGUAGE plpgsql; \
         CREATE TRIGGER fail_grant_{suffix} BEFORE UPDATE OF grants ON relay_members \
           FOR EACH ROW EXECUTE FUNCTION fail_grant_{suffix}();"
    )))
    .execute(state.db.pool())
    .await
    .expect("install grant-write failure");

    let event = sign(
        &admin,
        buzz_core::kind::RELAY_ADMIN_SET_GRANT,
        vec![
            strs(&["p", &member.public_key().to_hex()]),
            strs(&["grant", "maintainer", "true"]),
        ],
    );
    let auth = IngestAuth::Http {
        pubkey: admin.public_key(),
        scopes: vec![buzz_auth::Scope::AdminUsers],
        auth_method: HttpAuthMethod::Nip98,
        issuer: None,
    };
    let result = ingest_event(&state, &tenant, event, auth).await;

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER fail_grant_{suffix} ON relay_members; DROP FUNCTION fail_grant_{suffix}();"
    )))
    .execute(state.db.pool())
    .await
    .expect("remove grant-write failure");

    match result {
        Err(IngestError::Internal(message)) => assert_eq!(message, "error: failed to set grant"),
        Err(other) => panic!("grant write must map to a server error, got {other:?}"),
        Ok(_) => panic!("grant write unexpectedly succeeded"),
    }
    assert!(grants(&state, &tenant, &member).await.is_empty());
}

async fn roster_tags(state: &AppState, tenant: &TenantContext) -> Vec<Vec<String>> {
    let roster = state
        .db
        .query_events(
            buzz_db::Scope::Home(tenant.community()),
            &EventQuery {
                kinds: Some(vec![buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST as i32]),
                limit: Some(1),
                global_only: true,
                ..EventQuery::for_community(tenant.community())
            },
        )
        .await
        .expect("roster");
    roster[0]
        .event
        .tags
        .iter()
        .map(|t| t.as_slice().to_vec())
        .collect()
}

/// Ingests a kind:9007 for a new channel with `extra` tags. Returns the
/// channel id, or the relay's refusal.
pub(crate) async fn try_create(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    channel_id: Uuid,
    extra: &[&[&str]],
) -> Result<Uuid, String> {
    let mut tags = vec![
        strs(&["h", &channel_id.to_string()]),
        strs(&["name", &format!("c-{}", channel_id.simple())]),
    ];
    tags.extend(extra.iter().map(|t| strs(t)));
    match ingest_event(state, tenant, sign(keys, 9007, tags), http_auth(keys)).await {
        Ok(result) if result.accepted => Ok(channel_id),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

pub(crate) async fn create(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    extra: &[&[&str]],
) -> Result<Uuid, String> {
    try_create(state, tenant, keys, Uuid::new_v4(), extra).await
}

/// Owners and admins appoint maintainers; an admin cannot touch another
/// admin's grants; the target must be a member of the same community; and the
/// relay-signed roster lists the grant. A grant in one community gives
/// nothing in another, for the same pubkey.
/// Mutations: drop the role check from `set_relay_member_grant` → the admin
/// changes the other admin → RED; drop the grant tags from the roster → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn owners_and_admins_appoint_maintainers_within_their_community() {
    let state = state().await;
    let a = community(&state, "maintainers-a").await;
    let b = community(&state, "maintainers-b").await;
    let (owner, admin, other_admin, member, outsider) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    seed(&state, &a, &owner, "owner").await;
    seed(&state, &a, &admin, "admin").await;
    seed(&state, &a, &other_admin, "admin").await;
    seed(&state, &a, &member, "member").await;
    seed(&state, &b, &member, "member").await;

    set_grant(&state, &a, &admin, &member, "maintainer", true)
        .await
        .expect("admin appoints a member");
    assert_eq!(grants(&state, &a, &member).await, vec!["maintainer"]);
    let roster_page = state
        .db
        .list_relay_members_page(buzz_db::Scope::Home(a.community()), None, 10)
        .await
        .expect("read roster page");
    let member_pubkey = member.public_key().to_hex();
    let paged_member = roster_page
        .iter()
        .find(|row| row.pubkey == member_pubkey)
        .expect("member in roster page");
    assert_eq!(paged_member.grants, ["maintainer"]);
    assert!(
        grants(&state, &b, &member).await.is_empty(),
        "community B is untouched"
    );

    assert!(
        set_grant(&state, &a, &admin, &other_admin, "maintainer", true)
            .await
            .is_err()
    );
    assert!(grants(&state, &a, &other_admin).await.is_empty());
    set_grant(&state, &a, &owner, &other_admin, "maintainer", true)
        .await
        .expect("owner appoints an admin");
    assert!(set_grant(&state, &a, &admin, &owner, "maintainer", true)
        .await
        .is_err());
    assert!(set_grant(&state, &a, &member, &admin, "maintainer", true)
        .await
        .is_err());
    assert!(
        set_grant(&state, &a, &owner, &outsider, "maintainer", true)
            .await
            .is_err(),
        "a non-member cannot be appointed"
    );
    assert!(state
        .db
        .get_relay_member(
            buzz_db::Scope::Home(a.community()),
            &outsider.public_key().to_hex()
        )
        .await
        .expect("read")
        .is_none());

    let tags = roster_tags(&state, &a).await;
    assert!(tags.contains(&strs(&[
        "grant",
        &member.public_key().to_hex(),
        "maintainer"
    ])));
    assert!(tags.contains(&strs(&["member", &member.public_key().to_hex(), "member"])));

    set_grant(&state, &a, &admin, &member, "maintainer", false)
        .await
        .expect("admin revokes");
    assert!(grants(&state, &a, &member).await.is_empty());
    set_grant(
        &state,
        &a,
        &admin,
        &member,
        CommunityGrant::Moderator.as_str(),
        true,
    )
    .await
    .expect("moderator is independent");
    assert_eq!(grants(&state, &a, &member).await, vec!["moderator"]);
    let tags = roster_tags(&state, &a).await;
    assert!(tags.contains(&strs(&[
        "grant",
        &member.public_key().to_hex(),
        "moderator"
    ])));
    assert!(!tags.contains(&strs(&[
        "grant",
        &member.public_key().to_hex(),
        "maintainer"
    ])));
}

/// kind:9034 decides the signer's role again inside its transaction: a
/// demotion that commits while a grant is in flight refuses it, and the
/// target keeps their grants.
/// Mutation: decide the target roles from the handler's earlier role read →
/// the demoted admin's revoke commits → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_demoted_admin_cannot_change_grants() {
    let state = state().await;
    let tenant = community(&state, "grant-demote").await;
    let (owner, admin, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &admin, "admin").await;
    seed(&state, &tenant, &member, "member").await;
    set_grant(&state, &tenant, &owner, &member, "maintainer", true)
        .await
        .expect("appoint");

    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("pool");
    let mut demote = pool.begin().await.expect("begin");
    sqlx::query("UPDATE relay_members SET role = 'member' WHERE community_id = $1 AND pubkey = $2")
        .bind(tenant.community().as_uuid())
        .bind(admin.public_key().to_hex())
        .execute(&mut *demote)
        .await
        .expect("demote");

    let revoke = tokio::spawn({
        let (state, tenant, admin, member) =
            (state.clone(), tenant.clone(), admin.clone(), member.clone());
        async move { set_grant(&state, &tenant, &admin, &member, "maintainer", false).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !revoke.is_finished(),
        "the grant change waits for the demotion"
    );
    demote.commit().await.expect("commit");
    assert!(revoke.await.expect("revoke task").is_err());
    assert_eq!(grants(&state, &tenant, &member).await, vec!["maintainer"]);
}

/// Holds the community's membership-list lock on `tx`, as every roster
/// writer does while it commits.
pub(crate) async fn lock_membership_list(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    state: &AppState,
    tenant: &TenantContext,
) {
    buzz_db::relay_members::lock_membership_list(
        tx,
        tenant.community(),
        state.relay_keypair.public_key().as_bytes(),
    )
    .await
    .expect("membership-list lock");
}

/// `auto_join` authority is decided again at commit: an admin's edit racing
/// their demotion waits for it and is then refused.
/// Mutation: drop the authority recheck from `apply_channel_metadata_event`
/// → the edit commits after the demotion → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_auto_join_edit_racing_a_demotion_is_refused() {
    let state = state().await;
    let tenant = community(&state, "auto-join-demote").await;
    let (owner, admin) = (Keys::generate(), Keys::generate());
    seed(&state, &tenant, &owner, "owner").await;
    seed(&state, &tenant, &admin, "admin").await;
    let channel_id = create(&state, &tenant, &owner, &[]).await.expect("open");

    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("pool");
    let mut demote = pool.begin().await.expect("begin");
    sqlx::query("UPDATE relay_members SET role = 'member' WHERE community_id = $1 AND pubkey = $2")
        .bind(tenant.community().as_uuid())
        .bind(admin.public_key().to_hex())
        .execute(&mut *demote)
        .await
        .expect("demote");
    lock_membership_list(&mut demote, &state, &tenant).await;

    let edit = tokio::spawn({
        let (state, tenant, admin) = (state.clone(), tenant.clone(), admin.clone());
        async move {
            edit_channel(
                &state,
                &tenant,
                &admin,
                channel_id,
                &[&["auto_join", "true"]],
            )
            .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!edit.is_finished(), "the edit waits for the demotion");
    demote.commit().await.expect("commit");
    assert!(edit.await.expect("edit task").is_err());
    assert!(
        !state
            .db
            .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_id))
            .await
            .expect("channel")
            .auto_join
    );
}

/// The recheck takes the membership-list lock last, as roster writers do, so
/// an owner's `auto_join` and `unlisted` edit (which also touches the
/// community row) and a writer holding the community row, then the owner
/// rows, then the list lock both complete.
/// Mutation: take the authority recheck before the channel writes, with the
/// owner's roster row locked → deadlock → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_auto_join_edit_and_an_ownership_change_do_not_deadlock() {
    let state = state().await;
    let tenant = community(&state, "auto-join-owner-lock").await;
    let owner = Keys::generate();
    seed(&state, &tenant, &owner, "owner").await;
    let channel_id = create(&state, &tenant, &owner, &[]).await.expect("open");

    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("pool");
    let mut transfer = pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM communities WHERE id = $1 FOR NO KEY UPDATE")
        .bind(tenant.community().as_uuid())
        .execute(&mut *transfer)
        .await
        .expect("lock community");

    let edit = tokio::spawn({
        let (state, tenant, owner) = (state.clone(), tenant.clone(), owner.clone());
        async move {
            edit_channel(
                &state,
                &tenant,
                &owner,
                channel_id,
                &[&["auto_join", "true"], &["unlisted", "true"]],
            )
            .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    sqlx::query(
        "SELECT 1 FROM relay_members WHERE community_id = $1 AND role = 'owner' FOR UPDATE",
    )
    .bind(tenant.community().as_uuid())
    .execute(&mut *transfer)
    .await
    .expect("lock owners");
    lock_membership_list(&mut transfer, &state, &tenant).await;
    transfer.commit().await.expect("commit");
    edit.await.expect("edit task").expect("edit");
    assert!(
        state
            .db
            .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_id))
            .await
            .expect("channel")
            .auto_join
    );
}
