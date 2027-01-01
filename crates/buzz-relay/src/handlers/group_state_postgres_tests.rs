//! Postgres-backed tests for the relay-signed NIP-29 group-state events
//! (kinds 39000–39002) that channel creation and edits publish.

use std::sync::Arc;

use buzz_core::TenantContext;
use buzz_db::event::EventQuery;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use crate::handlers::ingest::{ingest_event, HttpAuthMethod, IngestAuth, IngestError};
use crate::state::AppState;
use buzz_auth::Scope;

/// Test state on the shared test database. The pool keeps sqlx's default
/// acquire timeout: `test_state_with_unreachable_database_url` waits only
/// 100 ms so closed-port tests fail fast, and a first connect to a busy CI
/// database can take longer than that (`PoolTimedOut`).
pub(crate) async fn state() -> Arc<AppState> {
    crate::state::tests::test_state_with_database_url_and_pool_options(
        &crate::test_support::database_url(),
        sqlx::postgres::PgPoolOptions::new(),
    )
    .await
}

pub(crate) async fn community(state: &AppState, label: &str) -> TenantContext {
    let host = format!("{label}-{}.test", Uuid::new_v4().simple());
    let community = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .expect("ensure community")
        .id;
    TenantContext::resolved(community, &host)
}

pub(crate) fn http_auth(keys: &Keys) -> IngestAuth {
    IngestAuth::Http {
        pubkey: keys.public_key(),
        scopes: vec![
            Scope::ChannelsWrite,
            Scope::MessagesWrite,
            Scope::AdminChannels,
            Scope::ChannelsRead,
        ],
        auth_method: HttpAuthMethod::Nip98,
        issuer: None,
    }
}

/// Ingest a kind:9007 that `keys` signs, with `extra` tags after the ID and
/// name, and return the new channel's ID.
pub(crate) async fn create_channel(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    extra: &[&[&str]],
) -> Uuid {
    let channel_id = Uuid::new_v4();
    let mut tags = vec![
        Tag::parse(["h", &channel_id.to_string()]).unwrap(),
        Tag::parse(["name", &format!("group-state-{}", channel_id.simple())]).unwrap(),
    ];
    for tag in extra {
        tags.push(Tag::parse(tag.iter().copied()).unwrap());
    }
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign 9007");
    ingest_event(state, tenant, event, http_auth(keys))
        .await
        .unwrap_or_else(|error| panic!("create channel: {error:?}"));
    channel_id
}

/// Create a group named `name` by ingesting the kind:9007 that `creator`
/// signs, with `members` as its initial `p` tags. `Err` is ingest's refusal,
/// such as a taken group name.
pub(crate) async fn try_make_group(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    creator: &Keys,
    name: &str,
    members: &[&Keys],
) -> Result<Uuid, String> {
    let id = Uuid::new_v4();
    let mut tags = vec![
        Tag::parse(["h", &id.to_string()]).unwrap(),
        Tag::parse(["name", name]).unwrap(),
        Tag::parse(["channel_type", "group"]).unwrap(),
    ];
    for member in members {
        tags.push(Tag::parse(["p", &member.public_key().to_hex()]).unwrap());
    }
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags(tags)
        .sign_with_keys(creator)
        .expect("sign 9007");
    match ingest_event(state, tenant, event, http_auth(creator)).await {
        Ok(result) if result.accepted => Ok(id),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// [`try_make_group`] with a fresh name, which must succeed.
pub(crate) async fn make_group(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    creator: &Keys,
    members: &[&Keys],
) -> Uuid {
    let name = format!("group-{}", Uuid::new_v4().simple());
    try_make_group(state, tenant, creator, &name, members)
        .await
        .expect("make group")
}

/// The current relay-signed group-state event of `kind` for `channel_id`.
pub(crate) async fn group_state_tags(
    state: &AppState,
    tenant: &TenantContext,
    channel_id: Uuid,
    kind: i32,
) -> Vec<Vec<String>> {
    let events = state
        .db
        .query_events(
            buzz_db::Scope::Community(tenant.community()),
            &EventQuery {
                kinds: Some(vec![kind]),
                d_tag: Some(channel_id.to_string()),
                limit: Some(1),
                ..EventQuery::for_community(tenant.community())
            },
        )
        .await
        .expect("query group state");
    let event = events
        .first()
        .unwrap_or_else(|| panic!("no kind:{kind} for {channel_id}"));
    event
        .event
        .tags
        .iter()
        .map(|tag| tag.as_slice().to_vec())
        .collect()
}

/// kind:39000 carries the channel's creation time, and an edit keeps it.
/// Mutation: use the edit time instead of `channels.created_at` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn metadata_carries_the_channel_creation_time() {
    let state = state().await;
    let tenant = community(&state, "group-state-created-at").await;
    let creator = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &creator, &[]).await;

    let created_at = |tags: &[Vec<String>]| -> Vec<String> {
        tags.iter()
            .filter(|tag| tag[0] == "created_at")
            .map(|tag| tag[1].clone())
            .collect()
    };
    let stored = state
        .db
        .get_channel_for_event_write(buzz_db::Scope::Channel(tenant.community(), channel_id))
        .await
        .expect("channel")
        .created_at
        .timestamp();
    let tags = group_state_tags(&state, &tenant, channel_id, 39000).await;
    assert_eq!(created_at(&tags), vec![stored.to_string()], "{tags:?}");

    // Move the creation time far into the past, then edit. The new 39000
    // must still report the creation time, not the time of the edit.
    sqlx::query("UPDATE channels SET created_at = to_timestamp(1577836800) WHERE id = $1")
        .bind(channel_id)
        .execute(state.db.pool())
        .await
        .expect("backdate channel");
    let edit = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["name", &format!("renamed-{}", channel_id.simple())]).unwrap(),
        ])
        .sign_with_keys(&creator)
        .unwrap();
    ingest_event(&state, &tenant, edit, http_auth(&creator))
        .await
        .expect("edit channel");
    let tags = group_state_tags(&state, &tenant, channel_id, 39000).await;
    assert!(
        tags.iter()
            .any(|tag| tag[0] == "name" && tag[1].starts_with("renamed-")),
        "edit published: {tags:?}"
    );
    assert_eq!(
        created_at(&tags),
        vec!["1577836800".to_string()],
        "{tags:?}"
    );
}

/// Every group-state kind carries the channel type and the creator, so
/// `#t` and `#P` filters match 39001 and 39002 as well as 39000.
/// Mutation: drop the identity tags from 39001 or 39002 → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn group_state_events_carry_type_then_creator() {
    let state = state().await;
    let tenant = community(&state, "group-state-identity").await;
    let creator = Keys::generate();
    let channel_id = create_channel(
        &state,
        &tenant,
        &creator,
        &[&["channel_type", "forum"], &["visibility", "private"]],
    )
    .await;

    let creator_hex = creator.public_key().to_hex();
    for kind in [39000, 39001, 39002] {
        let tags = group_state_tags(&state, &tenant, channel_id, kind).await;
        let t_tags: Vec<&Vec<String>> = tags.iter().filter(|tag| tag[0] == "t").collect();
        assert_eq!(
            t_tags.first().map(|tag| tag[1].as_str()),
            Some("forum"),
            "kind:{kind} must lead with the channel type: {tags:?}"
        );
        let creators: Vec<&str> = tags
            .iter()
            .filter(|tag| tag[0] == "P")
            .map(|tag| tag[1].as_str())
            .collect();
        assert_eq!(
            creators,
            vec![creator_hex.as_str()],
            "kind:{kind}: {tags:?}"
        );
    }
}

/// The creator tag names the kind:9007 signer, not the current owner.
/// Mutation: derive `P` from the owner role → RED after the transfer.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn creator_tag_survives_ownership_transfer() {
    let state = state().await;
    let tenant = community(&state, "group-state-creator").await;
    let creator = Keys::generate();
    let successor = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &creator, &[]).await;

    // Add the successor as owner, then the creator leaves.
    let channel_hex = channel_id.to_string();
    let add = EventBuilder::new(Kind::Custom(9000), "")
        .tags([
            Tag::parse(["h", &channel_hex]).unwrap(),
            Tag::parse(["p", &successor.public_key().to_hex()]).unwrap(),
            Tag::parse(["role", "owner"]).unwrap(),
        ])
        .sign_with_keys(&creator)
        .unwrap();
    ingest_event(&state, &tenant, add, http_auth(&creator))
        .await
        .expect("add successor");
    let leave = EventBuilder::new(Kind::Custom(9022), "")
        .tags([Tag::parse(["h", &channel_hex]).unwrap()])
        .sign_with_keys(&creator)
        .unwrap();
    ingest_event(&state, &tenant, leave, http_auth(&creator))
        .await
        .expect("creator leaves");

    let roster = group_state_tags(&state, &tenant, channel_id, 39002).await;
    assert!(
        !roster
            .iter()
            .any(|tag| tag[0] == "p" && tag[1] == creator.public_key().to_hex()),
        "creator left the roster: {roster:?}"
    );
    let creator_hex = creator.public_key().to_hex();
    for kind in [39001, 39002] {
        let tags = group_state_tags(&state, &tenant, channel_id, kind).await;
        assert!(
            tags.iter()
                .any(|tag| tag[0] == "P" && tag[1] == creator_hex),
            "kind:{kind} keeps the creator: {tags:?}"
        );
    }
}

/// Ingest a kind:9002 that `keys` signs for `channel_id` with `tags`.
pub(crate) async fn edit_channel(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    channel_id: Uuid,
    tags: &[&[&str]],
) -> Result<(), String> {
    let mut built = vec![Tag::parse(["h", &channel_id.to_string()]).unwrap()];
    for tag in tags {
        built.push(Tag::parse(tag.iter().copied()).unwrap());
    }
    let event = EventBuilder::new(Kind::Custom(9002), "")
        .tags(built)
        .sign_with_keys(keys)
        .expect("sign 9002");
    match ingest_event(state, tenant, event, http_auth(keys)).await {
        Ok(result) if result.accepted => Ok(()),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// The `t` values of a group-state event, in tag order.
async fn t_values(
    state: &AppState,
    tenant: &TenantContext,
    channel_id: Uuid,
    kind: i32,
) -> Vec<String> {
    group_state_tags(state, tenant, channel_id, kind)
        .await
        .into_iter()
        .filter(|tag| tag[0] == "t")
        .map(|tag| tag[1].clone())
        .collect()
}

/// Labels from kind:9007 follow the type tag on every group-state kind,
/// in the order given, without duplicates, and the creator `P` stays.
/// Mutation: publish labels before the type, or drop them from 39002 → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn create_publishes_labels_after_the_type() {
    let state = state().await;
    let tenant = community(&state, "group-state-labels").await;
    let creator = Keys::generate();
    let channel_id = create_channel(
        &state,
        &tenant,
        &creator,
        &[
            &["channel_type", "forum"],
            &["t", "workspace"],
            &["t", "team:core"],
            &["t", "workspace"],
        ],
    )
    .await;

    let record = state
        .db
        .get_channel(buzz_db::Scope::Channel(tenant.community(), channel_id))
        .await
        .expect("channel");
    assert_eq!(record.labels, vec!["workspace", "team:core"]);
    for kind in [39000, 39001, 39002] {
        assert_eq!(
            t_values(&state, &tenant, channel_id, kind).await,
            vec!["forum", "workspace", "team:core"],
            "kind:{kind}"
        );
        let tags = group_state_tags(&state, &tenant, channel_id, kind).await;
        assert!(
            tags.iter()
                .any(|tag| tag[0] == "P" && tag[1] == creator.public_key().to_hex()),
            "kind:{kind} keeps the creator: {tags:?}"
        );
    }
}

/// kind:9002 `t` tags replace the whole set, a lone `["t", ""]` clears
/// it, and an edit without `t` tags leaves it alone.
/// Mutation: append instead of replace, or treat `""` as a label → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn edit_replaces_and_clears_labels() {
    let state = state().await;
    let tenant = community(&state, "group-state-label-edit").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[&["t", "old"]]).await;

    edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["t", "new-a"], &["t", "new-b"]],
    )
    .await
    .expect("replace labels");
    for kind in [39000, 39001, 39002] {
        assert_eq!(
            t_values(&state, &tenant, channel_id, kind).await,
            vec!["stream", "new-a", "new-b"],
            "kind:{kind} after replace"
        );
    }

    edit_channel(&state, &tenant, &owner, channel_id, &[&["about", "x"]])
        .await
        .expect("edit about");
    assert_eq!(
        t_values(&state, &tenant, channel_id, 39000).await,
        vec!["stream", "new-a", "new-b"],
        "an edit without t tags keeps the labels"
    );

    edit_channel(&state, &tenant, &owner, channel_id, &[&["t", ""]])
        .await
        .expect("clear labels");
    for kind in [39000, 39001, 39002] {
        assert_eq!(
            t_values(&state, &tenant, channel_id, kind).await,
            vec!["stream"],
            "kind:{kind} after clear"
        );
    }
}

/// Bad label sets are refused before storage, on create and on edit.
/// Mutation: skip validation in either path → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn invalid_labels_are_refused() {
    let state = state().await;
    let tenant = community(&state, "group-state-label-invalid").await;
    let owner = Keys::generate();

    for bad in [vec!["t", "Upper"], vec!["t", "forum"], vec!["t"]] {
        let channel_id = Uuid::new_v4();
        let event = EventBuilder::new(Kind::Custom(9007), "")
            .tags([
                Tag::parse(["h", &channel_id.to_string()]).unwrap(),
                Tag::parse(["name", "bad-labels"]).unwrap(),
                Tag::parse(bad.clone()).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        let accepted = ingest_event(&state, &tenant, event, http_auth(&owner))
            .await
            .is_ok_and(|result| result.accepted);
        assert!(!accepted, "create with {bad:?} must fail");
        assert!(
            state
                .db
                .get_channel(buzz_db::Scope::Channel(tenant.community(), channel_id))
                .await
                .is_err(),
            "no channel row for {bad:?}"
        );
    }

    let channel_id = create_channel(&state, &tenant, &owner, &[&["t", "keep"]]).await;
    let nine: Vec<String> = (0..9).map(|i| format!("l{i}")).collect();
    let too_many: Vec<[&str; 2]> = nine.iter().map(|l| ["t", l.as_str()]).collect();
    let too_many: Vec<&[&str]> = too_many.iter().map(|t| t.as_slice()).collect();
    for tags in [
        vec![&["t", "workflow"][..]],
        vec![&["t", ""][..], &["t", "x"][..]],
        too_many,
    ] {
        assert!(
            edit_channel(&state, &tenant, &owner, channel_id, &tags)
                .await
                .is_err(),
            "edit with {tags:?} must fail"
        );
    }
    assert_eq!(
        t_values(&state, &tenant, channel_id, 39000).await,
        vec!["stream", "keep"]
    );
}

/// Only an owner or admin may change labels; a plain member may not.
/// The join must be accepted, so the refusal comes from the label rule and
/// not from "not a member".
/// Mutation: drop `t` from the privileged tag list → RED (the member's
/// edit is accepted).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn members_cannot_change_labels() {
    let state = state().await;
    let tenant = community(&state, "group-state-label-auth").await;
    let owner = Keys::generate();
    let member = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[&["t", "keep"]]).await;
    let join = EventBuilder::new(Kind::Custom(9021), "")
        .tags([Tag::parse(["h", &channel_id.to_string()]).unwrap()])
        .sign_with_keys(&member)
        .unwrap();
    let joined = ingest_event(&state, &tenant, join, http_auth(&member))
        .await
        .expect("member joins");
    assert!(joined.accepted, "join refused: {}", joined.message);

    assert!(
        edit_channel(&state, &tenant, &member, channel_id, &[&["t", "mine"]])
            .await
            .is_err(),
        "a member must not set labels"
    );
    assert_eq!(
        t_values(&state, &tenant, channel_id, 39000).await,
        vec!["stream", "keep"]
    );
}

/// An admin who is not the owner may change labels.
/// Mutation: allow only the owner role to set labels → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn admins_can_change_labels() {
    let state = state().await;
    let tenant = community(&state, "group-state-label-admin").await;
    let owner = Keys::generate();
    let admin = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[&["t", "keep"]]).await;
    let grant = EventBuilder::new(Kind::Custom(9000), "")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["p", &admin.public_key().to_hex()]).unwrap(),
            Tag::parse(["role", "admin"]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    let granted = ingest_event(&state, &tenant, grant, http_auth(&owner))
        .await
        .expect("owner adds admin");
    assert!(granted.accepted, "admin grant refused: {}", granted.message);

    edit_channel(&state, &tenant, &admin, channel_id, &[&["t", "theirs"]])
        .await
        .expect("an admin may set labels");
    assert_eq!(
        t_values(&state, &tenant, channel_id, 39000).await,
        vec!["stream", "theirs"]
    );
}

/// Ensure race: one creator sends two kind:9007s for the same label at
/// once. The relay keeps both channels, a `#P` + `#t` lookup finds both,
/// and every reader that follows the NIP-CL rule picks the same one: the
/// lowest stored creation time, then the lowest ID.
/// Mutation: rank by the 39000's own created_at after an edit, or let the
/// lookup miss one channel → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn racing_creates_resolve_to_the_same_oldest_channel() {
    let state = state().await;
    let tenant = community(&state, "group-state-ensure-race").await;
    let creator = Keys::generate();
    let extra: &[&[&str]] = &[&["t", "ensure-race"]];

    let (first, second) = tokio::join!(
        create_channel(&state, &tenant, &creator, extra),
        create_channel(&state, &tenant, &creator, extra),
    );
    assert_ne!(
        first, second,
        "both creates must succeed as separate channels"
    );

    // Edit whichever channel is older so its 39000 becomes the newest event.
    // Readers must still pick it, because it was created first.
    let created = |id: Uuid| {
        let state = state.clone();
        let tenant = tenant.clone();
        async move {
            state
                .db
                .get_channel_for_event_write(buzz_db::Scope::Channel(tenant.community(), id))
                .await
                .expect("channel")
                .created_at
                .timestamp()
        }
    };
    let mut ranked = [
        (created(first).await, first.to_string()),
        (created(second).await, second.to_string()),
    ];
    ranked.sort();
    let expected = ranked[0].1.clone();
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    edit_channel(
        &state,
        &tenant,
        &creator,
        expected.parse().unwrap(),
        &[&["about", "edited after the race"]],
    )
    .await
    .expect("edit the older channel");

    // Step 1 of Ensure: the creator's label lookup finds both channels.
    let found = req_event_ids(
        &state,
        &tenant,
        &creator,
        serde_json::json!({
            "kinds": [39000],
            "#P": [creator.public_key().to_hex()],
            "#t": ["ensure-race"],
        }),
    )
    .await;
    assert_eq!(found.len(), 2, "lookup must find both channels: {found:?}");

    let mut events = Vec::new();
    for id in [first, second] {
        let stored = state
            .db
            .query_events(
                buzz_db::Scope::Community(tenant.community()),
                &EventQuery {
                    kinds: Some(vec![39000]),
                    d_tag: Some(id.to_string()),
                    limit: Some(1),
                    ..EventQuery::for_community(tenant.community())
                },
            )
            .await
            .expect("query 39000");
        let event = stored.into_iter().next().expect("39000").event;
        assert!(
            found.contains(&event.id.to_hex()),
            "lookup returned the current 39000"
        );
        events.push(event);
    }
    // NIP-CL "Choosing one channel": the lowest `created_at` tag, then the
    // lowest channel ID. The edited channel's event is the newest, so this
    // only works if its tag still holds the stored creation time.
    let pick = |events: Vec<&nostr::Event>| {
        events
            .into_iter()
            .map(|event| {
                let created_at = event
                    .tags
                    .iter()
                    .find_map(|tag| match tag.as_slice() {
                        [name, value, ..] if name == buzz_core::channel::CHANNEL_CREATED_AT_TAG => {
                            value.parse::<u64>().ok()
                        }
                        _ => None,
                    })
                    .expect("created_at tag");
                (
                    created_at,
                    event.tags.identifier().expect("d tag").to_owned(),
                )
            })
            .min()
            .map(|(_, id)| id)
    };
    assert_eq!(pick(vec![&events[0], &events[1]]), Some(expected.clone()));
    assert_eq!(pick(vec![&events[1], &events[0]]), Some(expected));
}

/// An authenticated WebSocket connection for `reader`, and the receiver of
/// the frames the relay sends on it.
pub(crate) fn test_conn(
    tenant: &TenantContext,
    reader: &Keys,
) -> (
    Arc<crate::connection::ConnectionState>,
    tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) {
    test_conn_with_buffer(tenant, reader, 256)
}

/// A [`test_conn`] that local fan-out reaches: registered with the
/// connection manager under `reader`'s pubkey.
pub(crate) fn live_test_conn(
    state: &crate::state::AppState,
    tenant: &TenantContext,
    reader: &Keys,
) -> (
    Arc<crate::connection::ConnectionState>,
    tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) {
    let (conn, rx) = test_conn(tenant, reader);
    state.conn_manager.register(
        conn.conn_id,
        conn.send_tx.clone(),
        tokio::sync::mpsc::channel(4).0,
        tokio::sync::mpsc::channel(1).0,
        None,
        conn.cancel.clone(),
        tenant.community(),
        Arc::new(std::sync::atomic::AtomicU8::new(0)),
        Arc::new(tokio::sync::Mutex::new(Default::default())),
        3,
        crate::state::CommunityConnectionControl::new(conn.cancel.clone()),
    );
    state
        .conn_manager
        .set_authenticated_pubkey(conn.conn_id, reader.public_key().to_bytes().to_vec());
    (conn, rx)
}

/// [`test_conn`] with an outbound buffer of `buffer` frames.
pub(crate) fn test_conn_with_buffer(
    tenant: &TenantContext,
    reader: &Keys,
    buffer: usize,
) -> (
    Arc<crate::connection::ConnectionState>,
    tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) {
    test_conn_scoped(tenant, reader, buffer, None)
}

/// [`test_conn_with_buffer`] for a token limited to `channels`, when given.
pub(crate) fn test_conn_scoped(
    tenant: &TenantContext,
    reader: &Keys,
    buffer: usize,
    channels: Option<Vec<Uuid>>,
) -> (
    Arc<crate::connection::ConnectionState>,
    tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) {
    let (send_tx, send_rx) = tokio::sync::mpsc::channel(buffer);
    let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
    let cancel = tokio_util::sync::CancellationToken::new();
    let conn = Arc::new(crate::connection::ConnectionState {
        refusal_budget: Default::default(),
        conn_id: Uuid::new_v4(),
        tenant: tenant.clone(),
        remote_addr: "127.0.0.1:1234".parse().expect("addr"),
        auth_state: std::sync::Mutex::new(crate::connection::AuthState::Authenticated(
            buzz_auth::AuthContext {
                pubkey: reader.public_key(),
                scopes: Vec::new(),
                channel_ids: channels,
                auth_method: buzz_auth::AuthMethod::Nip42,
                agent_owner_pubkey: None,
            },
        )),
        subscriptions: Arc::new(tokio::sync::Mutex::new(Default::default())),
        send_tx,
        ctrl_tx,
        terminal_ctrl_tx: tokio::sync::mpsc::channel(1).0,
        cancel: cancel.clone(),
        backpressure_count: Arc::new(std::sync::atomic::AtomicU8::new(0)),
        grace_limit: 3,
        nip_fi_assertion: None,
        session_deadline: None,
        nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(cancel.clone()),
        community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
    });
    (conn, send_rx)
}

/// Run one historical REQ as `reader` and return the IDs of the events sent
/// before EOSE.
pub(crate) async fn req_event_ids(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: serde_json::Value,
) -> Vec<String> {
    let (conn, mut send_rx) = test_conn(tenant, reader);
    let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
    crate::handlers::req::handle_req("g".into(), vec![filter], vec![None], conn, state.clone())
        .await;
    let mut ids = Vec::new();
    while let Ok(frame) = send_rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("relay frame");
        match message[0].as_str() {
            Some("EVENT") => ids.push(message[2]["id"].as_str().expect("id").to_owned()),
            Some("EOSE") => return ids,
            other => panic!("unexpected frame {other:?}: {text}"),
        }
    }
    panic!("no EOSE; events so far: {ids:?}");
}

/// The current kind:39000 event ID for `channel_id`.
pub(crate) async fn metadata_event_id(
    state: &AppState,
    tenant: &TenantContext,
    channel_id: Uuid,
) -> String {
    state
        .db
        .query_events(
            buzz_db::Scope::Community(tenant.community()),
            &EventQuery {
                kinds: Some(vec![39000]),
                d_tag: Some(channel_id.to_string()),
                limit: Some(1),
                ..EventQuery::for_community(tenant.community())
            },
        )
        .await
        .expect("query 39000")
        .first()
        .expect("kind:39000")
        .event
        .id
        .to_hex()
}

/// A selective `#t` or `#P` REQ on group-state kinds returns its match even
/// when the match is older than a full page of other channels. The tag
/// match must run in SQL before `LIMIT`, not after it.
/// Mutation: drop `group_state_tag_values` from `filter_to_query_params` →
/// RED (the page holds only the newest unrelated channels).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn selective_label_and_creator_reqs_are_not_starved_by_limit() {
    let state = state().await;
    let tenant = community(&state, "group-state-pushdown").await;
    let needle_creator = Keys::generate();
    let other_creator = Keys::generate();
    let reader = Keys::generate();

    let needle = create_channel(&state, &tenant, &needle_creator, &[&["t", "needle"]]).await;
    // Group-state created_at has one-second resolution, and rows with the
    // same second sort by ID, so wait for the next second: then every other
    // channel's 39000 is strictly newer than the needle's.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    for _ in 0..6 {
        create_channel(&state, &tenant, &other_creator, &[&["t", "hay"]]).await;
    }
    let expected = vec![metadata_event_id(&state, &tenant, needle).await];

    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &reader,
            serde_json::json!({"kinds": [39000], "#t": ["needle"], "limit": 2}),
        )
        .await,
        expected,
        "#t label match"
    );
    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &reader,
            serde_json::json!({
                "kinds": [39000],
                "#P": [needle_creator.public_key().to_hex()],
                "limit": 2
            }),
        )
        .await,
        expected,
        "#P creator match"
    );
    assert!(
        req_event_ids(
            &state,
            &tenant,
            &reader,
            serde_json::json!({
                "kinds": [39000],
                "#P": [needle_creator.public_key().to_hex()],
                "#t": ["hay"],
                "limit": 2
            }),
        )
        .await
        .is_empty(),
        "#t and #P must both match"
    );
}

/// JSONB containment ignores order and repeats, so `[["t", "stream"]]`
/// contains `[["t", "t"]]` and a channel named `t` (`["name", "t"]`)
/// contains `[["t", "name"]]`. Those newer channels must not take the only
/// place in the page from an older channel with the label.
/// Mutation: drop the exact `EXISTS` match from `push_tag_value_filters` →
/// RED (each page holds only the newer channel, which the post-filter drops).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn label_reqs_are_not_starved_by_containment_false_matches() {
    let state = state().await;
    let tenant = community(&state, "group-state-containment").await;
    let creator = Keys::generate();
    let reader = Keys::generate();

    let labeled_t = create_channel(&state, &tenant, &creator, &[&["t", "t"]]).await;
    let labeled_name = create_channel(&state, &tenant, &creator, &[&["t", "name"]]).await;
    let expected_t = vec![metadata_event_id(&state, &tenant, labeled_t).await];
    let expected_name = vec![metadata_event_id(&state, &tenant, labeled_name).await];
    // Group-state created_at has one-second resolution; wait so the
    // unlabeled channel's 39000 is strictly newer.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let unlabeled = create_channel(&state, &tenant, &creator, &[]).await;
    edit_channel(&state, &tenant, &creator, unlabeled, &[&["name", "t"]])
        .await
        .expect("rename to t");

    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &reader,
            serde_json::json!({"kinds": [39000], "#t": ["t"], "limit": 1}),
        )
        .await,
        expected_t,
        "label t"
    );
    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &reader,
            serde_json::json!({"kinds": [39000], "#t": ["name"], "limit": 1}),
        )
        .await,
        expected_name,
        "label name"
    );
}

/// Whether a group-state tag list has a bare `[name]` marker tag.
fn has_marker(tags: &[Vec<String>], name: &str) -> bool {
    tags.iter().any(|tag| tag.len() == 1 && tag[0] == name)
}

/// A system channel is private unless its creator asks for open, and its
/// kind:39000 carries NIP-29 `hidden` exactly while it is private.
/// Mutation: default system channels to open, or drop the `hidden` rule →
/// RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn system_channel_defaults_private_and_hidden() {
    let state = state().await;
    let tenant = community(&state, "group-state-system").await;
    let creator = Keys::generate();

    let private = create_channel(&state, &tenant, &creator, &[&["channel_type", "system"]]).await;
    let tags = group_state_tags(&state, &tenant, private, 39000).await;
    assert!(has_marker(&tags, "private"), "default private: {tags:?}");
    assert!(
        has_marker(&tags, "hidden"),
        "private system is hidden: {tags:?}"
    );
    assert_eq!(
        t_values(&state, &tenant, private, 39000).await.first(),
        Some(&"system".to_string())
    );

    edit_channel(
        &state,
        &tenant,
        &creator,
        private,
        &[&["visibility", "open"]],
    )
    .await
    .expect("open the channel");
    let tags = group_state_tags(&state, &tenant, private, 39000).await;
    assert!(has_marker(&tags, "public"), "opened: {tags:?}");
    assert!(
        !has_marker(&tags, "hidden"),
        "open system is not hidden: {tags:?}"
    );

    let open = create_channel(
        &state,
        &tenant,
        &creator,
        &[&["channel_type", "system"], &["visibility", "open"]],
    )
    .await;
    let tags = group_state_tags(&state, &tenant, open, 39000).await;
    assert!(has_marker(&tags, "public"), "explicit open: {tags:?}");
    assert!(!has_marker(&tags, "hidden"), "{tags:?}");

    // Other types keep the open default and are not hidden.
    let stream = create_channel(&state, &tenant, &creator, &[]).await;
    let tags = group_state_tags(&state, &tenant, stream, 39000).await;
    assert!(has_marker(&tags, "public"), "{tags:?}");
    assert!(!has_marker(&tags, "hidden"), "{tags:?}");
}

/// A kind:9007 without an `h` tag is refused before it is stored. Its channel
/// would be created only after the event committed, so a refused create (a
/// taken name, for example) would still answer accepted.
/// Mutation: drop the `h`-tag refusal in `ingest_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn create_without_h_tag_is_refused_before_it_is_stored() {
    let state = state().await;
    let tenant = community(&state, "group-state-create-no-h").await;
    let creator = Keys::generate();

    let name = format!("no-h-{}", Uuid::new_v4().simple());
    let create = EventBuilder::new(Kind::Custom(9007), "")
        .tags([Tag::parse(["name", &name]).unwrap()])
        .sign_with_keys(&creator)
        .expect("sign 9007");
    let event_id = create.id;
    match ingest_event(&state, &tenant, create, http_auth(&creator)).await {
        Err(IngestError::Rejected(message)) => assert_eq!(
            message,
            "invalid: create-group must include an h tag with the new channel id"
        ),
        Err(other) => panic!("expected a refusal, got {other:?}"),
        Ok(result) => panic!("expected a refusal, got {:?}", result.message),
    }

    let channels: i64 =
        sqlx::query_scalar("SELECT count(*) FROM channels WHERE community_id = $1 AND name = $2")
            .bind(*tenant.community().as_uuid())
            .bind(&name)
            .fetch_one(state.db.pool())
            .await
            .unwrap();
    assert_eq!(channels, 0, "no channel is created");
    assert!(
        state
            .db
            .get_event_by_id(
                buzz_db::Scope::Community(tenant.community()),
                event_id.as_bytes()
            )
            .await
            .unwrap()
            .is_none(),
        "the refused create is not stored"
    );
}

/// A removed creator's kind:9021 that passes the open-channel check while the
/// channel becomes private must be refused, not restore the creator as owner.
/// The test holds the channel's membership lock, so the join passes the
/// relay's open-channel check and then waits in `put_member`. Under that lock
/// the channel becomes private; the join then resumes on a private channel.
/// Mutation: treat a creator with no active row as a bootstrap → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn removed_creator_join_racing_a_private_switch_is_refused() {
    // Its own pool with the normal acquire timeout: the test holds one
    // connection and the waiting join holds another, which the shared test
    // state's 100 ms timeout does not tolerate on a loaded machine.
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect test pool");
    let state = crate::state::tests::test_state_with_database_pool(pool.clone()).await;
    let tenant = community(&state, "group-state-creator-rejoin").await;
    let creator = Keys::generate();
    let other_owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &creator, &[]).await;
    let creator_bytes = creator.public_key().to_bytes().to_vec();
    let other_bytes = other_owner.public_key().to_bytes().to_vec();
    let community_id = tenant.community();

    state
        .db
        .put_member(
            buzz_db::Scope::Channel(community_id, channel_id),
            &other_bytes,
            Some(buzz_db::channel::MemberRole::Owner),
            Some(&creator_bytes),
        )
        .await
        .expect("add a second owner");
    state
        .db
        .remove_member(
            buzz_db::Scope::Channel(community_id, channel_id),
            &creator_bytes,
            &other_bytes,
        )
        .await
        .expect("remove the creator");
    state.invalidate_membership(&tenant, channel_id, &creator_bytes);

    let lock_key = format!(
        "buzz_channel_membership:{}:{}",
        community_id.as_uuid(),
        channel_id
    );
    let mut holder = pool.begin().await.expect("begin lock holder");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&lock_key)
        .execute(&mut *holder)
        .await
        .expect("hold the membership lock");

    let join = EventBuilder::new(Kind::Custom(9021), "")
        .tags([Tag::parse(["h", &channel_id.to_string()]).unwrap()])
        .sign_with_keys(&creator)
        .unwrap();
    let join_task = tokio::spawn({
        let state = Arc::clone(&state);
        let tenant = tenant.clone();
        let auth = http_auth(&creator);
        async move { ingest_event(&state, &tenant, join, auth).await }
    });

    // Wait until the join is blocked on the membership lock, so its
    // open-channel check has already passed.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
             AND ((classid::bigint << 32) | objid::bigint) = hashtextextended($1, 0))",
        )
        .bind(&lock_key)
        .fetch_one(&pool)
        .await
        .expect("read lock waiters");
        if waiting {
            break;
        }
        assert!(
            !join_task.is_finished(),
            "the join finished without waiting for the lock"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "the join never waited for the membership lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    sqlx::query("UPDATE channels SET visibility = 'private' WHERE community_id = $1 AND id = $2")
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .execute(&mut *holder)
        .await
        .expect("make the channel private");
    holder.commit().await.expect("release the membership lock");

    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), join_task)
        .await
        .expect("the join returns after the lock is released")
        .expect("join task must not panic");

    let role = state
        .db
        .get_member_role(
            buzz_db::Scope::Channel(community_id, channel_id),
            &creator_bytes,
        )
        .await
        .expect("read creator role");
    assert_eq!(
        role, None,
        "a removed creator must not rejoin a channel that became private"
    );
}

/// Where a join's kind:39000 publisher is held while a kind:9002 edit races it.
#[derive(Clone, Copy, Debug)]
enum HoldPublisher {
    /// Before it takes the replacement lock: the edit publishes in full
    /// while the join is held, so anything the join read before the lock is
    /// stale by the time it stores.
    BeforeLock,
    /// After it has read behind the lock: the edit's publisher waits for the
    /// join's, then must still win with the edit's state.
    AfterRead,
}

/// A join's kind:39000 publisher cannot replace a racing edit's kind:39000
/// with state read before the edit. In the e2e
/// `test_nip29_announce_channel_wire`, an admission auto-joined a default
/// channel while a relay admin's kind:9002 cleared `auto_join`; the join read
/// `auto_join` first, stored after the edit at a later second, and the stale
/// tag stayed live.
///
/// Two legs. `BeforeLock` holds the join immediately before it takes the
/// lock, lets the edit publish in full, then releases it: a channel or
/// member read done before the lock (`get_channel_for_event_write`,
/// `get_members_for_event_write`) stores stale tags last → RED. `AfterRead`
/// holds the join after its read behind the lock until the edit is waiting
/// for that lock, so the edit must still win with its own state.
///
/// Both legs also check the timestamps. A superseded kind:39000 is deleted,
/// so the coordinate stores exactly one row, and it is two seconds past the
/// pinned one: each of the two publications stored the live `created_at`
/// plus a second. The live event is first pinned an hour ahead, so the clock
/// cannot separate the two publishers. Mutation: take the live `created_at`
/// before the lock → RED every time: the publisher that locks second
/// computes the same second as the first, and either loses the id tie and
/// stores nothing, or wins it and repeats the second; either way the live
/// row is one second past the pinned one.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_publisher_that_read_before_an_edit_cannot_replace_it() {
    for hold in [HoldPublisher::BeforeLock, HoldPublisher::AfterRead] {
        join_publisher_held_against_an_auto_join_edit(hold).await;
    }
}

/// `created_at` of every stored relay-signed kind:39000 row for
/// `channel_id`, in storage order. Superseded rows are deleted, so a
/// soft-deleted row here would come only from channel deletion or an older
/// relay.
async fn stored_metadata_created_at(
    state: &AppState,
    tenant: &TenantContext,
    channel_id: Uuid,
) -> Vec<chrono::DateTime<chrono::Utc>> {
    sqlx::query_scalar(
        "SELECT created_at FROM events WHERE community_id = $1 AND kind = 39000 \
         AND pubkey = $2 AND channel_id = $3 ORDER BY received_at ASC",
    )
    .bind(tenant.community().as_uuid())
    .bind(state.relay_keypair.public_key().to_bytes().as_slice())
    .bind(channel_id)
    .fetch_all(state.db.pool())
    .await
    .expect("read every kind:39000 row")
}

async fn join_publisher_held_against_an_auto_join_edit(hold: HoldPublisher) {
    let state = state().await;
    let tenant = community(&state, "group-state-stale-publisher").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let admin = Keys::generate();
    state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(tenant.community()),
            &admin.public_key().to_hex(),
            "admin",
            None,
            &Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("seed relay admin");
    edit_channel(
        &state,
        &tenant,
        &admin,
        channel_id,
        &[&["auto_join", "true"]],
    )
    .await
    .expect("set auto_join");
    // Pin the live event an hour ahead: from here on every publication is
    // stored at the live `created_at` plus one, whatever the clock says.
    let pinned = EventBuilder::new(Kind::Custom(39000), "")
        .tags(
            group_state_tags(&state, &tenant, channel_id, 39000)
                .await
                .into_iter()
                .map(|tag| Tag::parse(tag).expect("tag")),
        )
        .custom_created_at(nostr::Timestamp::now() + 3600)
        .sign_with_keys(&state.relay_keypair)
        .expect("sign pinned kind:39000");
    assert!(
        state
            .db
            .replace_addressable_event(
                buzz_db::Scope::Channel(tenant.community(), channel_id),
                &pinned
            )
            .await
            .expect("store pinned kind:39000")
            .1
    );
    let pinned_at = chrono::DateTime::from_timestamp(pinned.created_at.as_secs() as i64, 0)
        .expect("pinned created_at");
    assert_eq!(
        stored_metadata_created_at(&state, &tenant, channel_id).await,
        [pinned_at],
        "{hold:?}: the pinned kind:39000 deleted the heads it superseded"
    );

    let (arrived, release) = match hold {
        HoldPublisher::BeforeLock => {
            crate::nip_fi_test_hooks::group_state_lock_hook::arm(tenant.community())
        }
        HoldPublisher::AfterRead => {
            crate::nip_fi_test_hooks::group_state_read_hook::arm(tenant.community())
        }
    };
    let joiner = Keys::generate();
    let join = EventBuilder::new(Kind::Custom(9021), "")
        .tags([Tag::parse(["h", &channel_id.to_string()]).unwrap()])
        .sign_with_keys(&joiner)
        .unwrap();
    let join_task = tokio::spawn({
        let state = Arc::clone(&state);
        let tenant = tenant.clone();
        let auth = http_auth(&joiner);
        async move { ingest_event(&state, &tenant, join, auth).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), arrived)
        .await
        .unwrap_or_else(|_| panic!("{hold:?}: the join publishes kind:39000"))
        .unwrap_or_else(|_| panic!("{hold:?}: the hook stays armed until the join reaches it"));

    let edit_task = tokio::spawn({
        let state = Arc::clone(&state);
        let tenant = tenant.clone();
        async move {
            edit_channel(
                &state,
                &tenant,
                &admin,
                channel_id,
                &[&["auto_join", "false"]],
            )
            .await
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !edit_task.is_finished() {
        if matches!(hold, HoldPublisher::AfterRead) {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
            )
            .fetch_one(state.db.pool())
            .await
            .expect("read lock waiters");
            if waiting {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{hold:?}: the edit neither finished nor waited for the held publisher"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    release.notify_one();

    let joined = join_task
        .await
        .expect("join task must not panic")
        .unwrap_or_else(|error| panic!("{hold:?}: join: {error:?}"));
    assert!(joined.accepted, "{hold:?}: join: {}", joined.message);
    edit_task
        .await
        .expect("edit task must not panic")
        .unwrap_or_else(|error| panic!("{hold:?}: clear auto_join: {error}"));
    let tags = group_state_tags(&state, &tenant, channel_id, 39000).await;
    assert!(
        !tags.contains(&vec!["auto_join".to_string()]),
        "{hold:?}: the join's stale kind:39000 replaced the edit's: {tags:?}"
    );
    assert_eq!(
        stored_metadata_created_at(&state, &tenant, channel_id).await,
        [pinned_at + chrono::Duration::seconds(2)],
        "{hold:?}: the join and the edit each publish one second past the live kind:39000, \
         and each deletes the head it supersedes"
    );
}

/// A create or rename that would list a second open channel under a taken
/// name is refused with its reason as a client error, and stores nothing.
/// Mutation: let `ChannelNameTaken` fall through to the internal-error arm
/// of either kind → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_taken_open_name_is_refused_as_a_client_error() {
    let state = state().await;
    let tenant = community(&state, "group-state-name-taken").await;
    let owner = Keys::generate();
    let create = |name: &str| {
        let channel_id = Uuid::new_v4();
        let event = EventBuilder::new(Kind::Custom(9007), "")
            .tags([
                Tag::parse(["h", &channel_id.to_string()]).unwrap(),
                Tag::parse(["name", name]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .expect("sign 9007");
        (channel_id, event)
    };

    let (_, first) = create("launch");
    assert!(
        ingest_event(&state, &tenant, first, http_auth(&owner))
            .await
            .expect("first create")
            .accepted
    );

    let (second, event) = create("Launch");
    match ingest_event(&state, &tenant, event, http_auth(&owner)).await {
        Err(IngestError::Rejected(message)) => assert_eq!(
            message,
            "invalid: an open channel named \"Launch\" already exists"
        ),
        Err(other) => panic!("expected a refusal, got {other:?}"),
        Ok(result) => panic!("expected a refusal, got {:?}", result.message),
    }
    assert!(
        state
            .db
            .get_channel(buzz_db::Scope::Channel(tenant.community(), second))
            .await
            .is_err(),
        "the refused create stores no channel"
    );

    let other = create_channel(&state, &tenant, &owner, &[]).await;
    let before = state
        .db
        .get_channel(buzz_db::Scope::Channel(tenant.community(), other))
        .await
        .expect("channel")
        .name;
    let rename = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &other.to_string()]).unwrap(),
            Tag::parse(["name", "LAUNCH"]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .expect("sign 9002");
    let rename_id = rename.id;
    match ingest_event(&state, &tenant, rename, http_auth(&owner)).await {
        Err(IngestError::Rejected(message)) => assert_eq!(
            message,
            "invalid: an open channel named \"LAUNCH\" already exists"
        ),
        Err(other) => panic!("expected a refusal, got {other:?}"),
        Ok(result) => panic!("expected a refusal, got {:?}", result.message),
    }
    assert_eq!(
        state
            .db
            .get_channel(buzz_db::Scope::Channel(tenant.community(), other))
            .await
            .expect("channel")
            .name,
        before,
        "the refused rename keeps the name"
    );
    let stored: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM events WHERE community_id = $1 AND id = $2)",
    )
    .bind(tenant.community().as_uuid())
    .bind(rename_id.as_bytes().as_slice())
    .fetch_one(state.db.pool())
    .await
    .expect("look up the 9002");
    assert!(!stored, "the refused 9002 is not stored");
}

/// A relay operator who is not a channel member may rename the channel, and
/// the relay publishes the new name in kind:39000. The operator may change
/// nothing else, and a relay moderator may not rename it.
/// An operator who owns an archived listed channel may rename it as well, but
/// not an archived unlisted one.
/// Mutation: drop the operator branch in `validate_admin_event`, or drop its
/// `is_rename_only` or operator-role condition, or set `operator_rename` only
/// without channel authority, or drop `locked.listed()` from the archived
/// exemption → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_relay_operator_may_only_rename_a_channel() {
    let state = state().await;
    let tenant = community(&state, "group-state-operator-rename").await;
    let owner = Keys::generate();
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let operator = Keys::generate();
    let moderator = Keys::generate();
    for (keys, role) in [(&operator, "operator"), (&moderator, "moderator")] {
        state
            .db
            .control_plane()
            .upsert_relay_operator(
                &keys.public_key().to_bytes(),
                role,
                &owner.public_key().to_bytes(),
                true,
            )
            .await
            .expect("grant relay role");
    }
    let edit = |keys: &Keys, tags: &[&[&str]]| {
        let mut all = vec![Tag::parse(["h", &channel.to_string()]).unwrap()];
        all.extend(
            tags.iter()
                .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
        );
        EventBuilder::new(Kind::Custom(9002), "")
            .tags(all)
            .sign_with_keys(keys)
            .expect("sign 9002")
    };
    let community_id = tenant.community();
    let name = |state: Arc<AppState>| async move {
        state
            .db
            .get_channel(buzz_db::Scope::Channel(community_id, channel))
            .await
            .expect("channel")
            .name
    };
    let before = name(state.clone()).await;

    for (keys, tags) in [
        (&moderator, &[&["name", "by-moderator"][..]][..]),
        (
            &operator,
            &[&["name", "by-operator"][..], &["about", "changed"][..]][..],
        ),
    ] {
        match ingest_event(&state, &tenant, edit(keys, tags), http_auth(keys)).await {
            Err(IngestError::Rejected(message)) => {
                assert!(message.contains("not authorized"), "{message}")
            }
            Err(other) => panic!("expected a refusal, got {other:?}"),
            Ok(result) => panic!("expected a refusal, got {:?}", result.message),
        }
        assert_eq!(name(state.clone()).await, before);
    }

    // The rename repairs archived duplicates too, so archive the channel. An
    // owner still may not edit it while it is archived.
    state
        .db
        .archive_channel(buzz_db::Scope::Channel(community_id, channel))
        .await
        .expect("archive");
    match ingest_event(
        &state,
        &tenant,
        edit(&owner, &[&["name", "by-owner"]]),
        http_auth(&owner),
    )
    .await
    {
        Err(IngestError::Rejected(message)) => assert!(message.contains("archived"), "{message}"),
        Err(other) => panic!("expected a refusal, got {other:?}"),
        Ok(result) => panic!("expected a refusal, got {:?}", result.message),
    }
    assert_eq!(name(state.clone()).await, before);

    let renamed = ingest_event(
        &state,
        &tenant,
        edit(&operator, &[&["name", "renamed-by-operator"]]),
        http_auth(&operator),
    )
    .await
    .unwrap_or_else(|error| panic!("operator rename: {error:?}"));
    assert!(renamed.accepted, "{}", renamed.message);
    assert_eq!(name(state.clone()).await, "renamed-by-operator");
    assert!(
        state
            .db
            .get_channel(buzz_db::Scope::Channel(community_id, channel))
            .await
            .expect("channel")
            .archived_at
            .is_some(),
        "the rename keeps the channel archived"
    );
    let tags = group_state_tags(&state, &tenant, channel, 39000).await;
    assert!(
        tags.iter()
            .any(|tag| tag.len() >= 2 && tag[0] == "name" && tag[1] == "renamed-by-operator"),
        "{tags:?}"
    );

    // An operator who owns an archived listed channel may rename it too, and
    // it stays archived: the operator rule holds whatever the channel role.
    let owned = create_channel(&state, &tenant, &operator, &[]).await;
    state
        .db
        .archive_channel(buzz_db::Scope::Channel(community_id, owned))
        .await
        .expect("archive");
    let rename = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &owned.to_string()]).unwrap(),
            Tag::parse(["name", "renamed-by-owning-operator"]).unwrap(),
        ])
        .sign_with_keys(&operator)
        .expect("sign 9002");
    let renamed = ingest_event(&state, &tenant, rename, http_auth(&operator))
        .await
        .unwrap_or_else(|error| panic!("owning operator rename: {error:?}"));
    assert!(renamed.accepted, "{}", renamed.message);
    let owned = state
        .db
        .get_channel(buzz_db::Scope::Channel(community_id, owned))
        .await
        .expect("channel");
    assert_eq!(owned.name, "renamed-by-owning-operator");
    assert!(owned.archived_at.is_some(), "the rename keeps it archived");

    // The archived exemption covers only a listed channel: the same operator
    // may not rename an archived unlisted channel it owns.
    let hidden = create_channel(&state, &tenant, &operator, &[&["unlisted", "true"]]).await;
    state
        .db
        .archive_channel(buzz_db::Scope::Channel(community_id, hidden))
        .await
        .expect("archive");
    let rename = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &hidden.to_string()]).unwrap(),
            Tag::parse(["name", "hidden-renamed"]).unwrap(),
        ])
        .sign_with_keys(&operator)
        .expect("sign 9002");
    match ingest_event(&state, &tenant, rename, http_auth(&operator)).await {
        Err(IngestError::Rejected(message)) => assert!(message.contains("archived"), "{message}"),
        Err(other) => panic!("expected a refusal, got {other:?}"),
        Ok(result) => panic!("expected a refusal, got {:?}", result.message),
    }
    assert_ne!(
        state
            .db
            .get_channel(buzz_db::Scope::Channel(community_id, hidden))
            .await
            .expect("channel")
            .name,
        "hidden-renamed"
    );
}

/// An owner may make a channel private or unlisted after the relay has
/// validated an operator's rename and before the rename is stored. The store
/// decides under the channel row lock, so the rename is refused then and the
/// name is unchanged.
/// Mutation: drop the `operator_rename && !locked.listed()` check in
/// `apply_channel_metadata_event`, or never set `operator_rename` in
/// `persist_edit_metadata` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_operator_rename_is_refused_when_the_channel_stops_being_listed() {
    let state = state().await;
    let tenant = community(&state, "group-state-operator-race").await;
    let owner = Keys::generate();
    let operator = Keys::generate();
    state
        .db
        .control_plane()
        .upsert_relay_operator(
            &operator.public_key().to_bytes(),
            "operator",
            &owner.public_key().to_bytes(),
            true,
        )
        .await
        .expect("grant relay role");
    let edit = |keys: &Keys, channel: Uuid, tag: [&str; 2]| {
        EventBuilder::new(Kind::Custom(9002), "")
            .tags([
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(tag).unwrap(),
            ])
            .sign_with_keys(keys)
            .expect("sign 9002")
    };

    for change in [["visibility", "private"], ["unlisted", "true"]] {
        let channel = create_channel(&state, &tenant, &owner, &[]).await;
        let before = state
            .db
            .get_channel(buzz_db::Scope::Channel(tenant.community(), channel))
            .await
            .expect("channel")
            .name;
        let rename = edit(&operator, channel, ["name", "by-operator"]);
        super::side_effects::validate_admin_event(&tenant, 9002, &rename, &state)
            .await
            .unwrap_or_else(|error| panic!("{change:?}: the listed channel validates: {error}"));

        let hidden = ingest_event(
            &state,
            &tenant,
            edit(&owner, channel, change),
            http_auth(&owner),
        )
        .await
        .unwrap_or_else(|error| panic!("{change:?}: owner change: {error:?}"));
        assert!(hidden.accepted, "{change:?}: {}", hidden.message);

        let error = super::side_effects::persist_edit_metadata(&tenant, &rename, &state, false)
            .await
            .err()
            .unwrap_or_else(|| panic!("{change:?}: the rename must be refused"));
        assert!(
            format!("{error:#}").contains("only a listed channel"),
            "{change:?}: {error:#}"
        );
        let after = state
            .db
            .get_channel(buzz_db::Scope::Channel(tenant.community(), channel))
            .await
            .expect("channel")
            .name;
        assert_eq!(after, before, "{change:?}");
    }
}

/// The operator rename covers only listed channels: open, not unlisted, a
/// stream or forum. A relay operator may not rename a private channel, an
/// unlisted channel or a DM.
/// Mutation: drop the listed check in `operator_may_rename` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_relay_operator_may_not_rename_an_unlisted_channel() {
    let state = state().await;
    let tenant = community(&state, "group-state-operator-unlisted").await;
    let owner = Keys::generate();
    let other = Keys::generate();
    let operator = Keys::generate();
    state
        .db
        .control_plane()
        .upsert_relay_operator(
            &operator.public_key().to_bytes(),
            "operator",
            &owner.public_key().to_bytes(),
            true,
        )
        .await
        .expect("grant relay role");
    let private = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
    let unlisted = create_channel(&state, &tenant, &owner, &[&["unlisted", "true"]]).await;
    let (dm, _) = state
        .db
        .open_dm(
            buzz_db::Scope::Home(tenant.community()),
            &[
                &owner.public_key().to_bytes(),
                &other.public_key().to_bytes(),
            ],
            &owner.public_key().to_bytes(),
            false,
            &|_: &str, _: &[u8]| Ok(()),
        )
        .await
        .expect("open dm");

    for (label, channel) in [("private", private), ("unlisted", unlisted), ("dm", dm.id)] {
        let before = state
            .db
            .get_channel(buzz_db::Scope::Channel(tenant.community(), channel))
            .await
            .expect("channel");
        if label == "unlisted" {
            assert!(before.unlisted, "the channel is unlisted");
        }
        let event = EventBuilder::new(Kind::Custom(9002), "")
            .tags([
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["name", "by-operator"]).unwrap(),
            ])
            .sign_with_keys(&operator)
            .expect("sign 9002");
        match ingest_event(&state, &tenant, event, http_auth(&operator)).await {
            Err(IngestError::Rejected(_)) => {}
            Err(other) => panic!("{label}: expected a refusal, got {other:?}"),
            Ok(result) => panic!("{label}: expected a refusal, got {:?}", result.message),
        }
        let after = state
            .db
            .get_channel(buzz_db::Scope::Channel(tenant.community(), channel))
            .await
            .expect("channel");
        assert_eq!(after.name, before.name, "{label}");
    }
}

/// Ingest a kind:9000 from `actor` putting `target` in `channel_id` as `role`.
async fn put_role(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    channel_id: Uuid,
    target: &Keys,
    role: &str,
) {
    let event = EventBuilder::new(Kind::Custom(9000), "")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["p", &target.public_key().to_hex()]).unwrap(),
            Tag::parse(["role", role]).unwrap(),
        ])
        .sign_with_keys(actor)
        .unwrap();
    ingest_event(state, tenant, event, http_auth(actor))
        .await
        .unwrap_or_else(|error| panic!("put {role}: {error:?}"));
}

async fn workflow_enabled(state: &AppState, tenant: &TenantContext, id: Uuid) -> bool {
    state
        .db
        .get_workflow(buzz_db::Scope::Community(tenant.community()), id)
        .await
        .expect("workflow")
        .enabled
}

/// A member demoted to writer (or guest) stops running its workflows in the
/// channel, as after a removal or a leave, so a run waiting on approval cannot
/// resume. A member who keeps a writing role, and the demoted member's other
/// channels, are untouched.
/// Mutation: delete the `disable_departed_member_workflows` call in
/// `persist_put_user` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn demotion_to_a_role_that_cannot_write_disables_the_workflows() {
    let state = state().await;
    let tenant = community(&state, "group-state-demote-workflows").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let other_channel = create_channel(&state, &tenant, &owner, &[]).await;

    let members = [Keys::generate(), Keys::generate(), Keys::generate()];
    let [writer, guest, stays] = &members;
    let mut workflows = Vec::new();
    for member in &members {
        put_role(&state, &tenant, &owner, channel_id, member, "member").await;
        state
            .db
            .ensure_user(
                buzz_db::Scope::Home(tenant.community()),
                &member.public_key().to_bytes(),
            )
            .await
            .expect("ensure workflow owner");
        let mut ids = Vec::new();
        for channel in [channel_id, other_channel] {
            ids.push(
                state
                    .db
                    .create_workflow(
                        buzz_db::Scope::Channel(tenant.community(), channel),
                        &member.public_key().to_bytes(),
                        "wf",
                        "{}",
                        &[7u8; 32],
                    )
                    .await
                    .expect("create workflow"),
            );
        }
        workflows.push(ids);
    }
    for ids in &workflows {
        for id in ids {
            assert!(workflow_enabled(&state, &tenant, *id).await);
        }
    }

    put_role(&state, &tenant, &owner, channel_id, writer, "writer").await;
    put_role(&state, &tenant, &owner, channel_id, guest, "guest").await;
    put_role(&state, &tenant, &owner, channel_id, stays, "admin").await;

    assert!(!workflow_enabled(&state, &tenant, workflows[0][0]).await);
    assert!(!workflow_enabled(&state, &tenant, workflows[1][0]).await);
    assert!(workflow_enabled(&state, &tenant, workflows[2][0]).await);
    for ids in &workflows {
        assert!(
            workflow_enabled(&state, &tenant, ids[1]).await,
            "workflows in another channel keep running"
        );
    }
}

/// A writer's kind:9021 in an open channel is a no-op: it keeps its writer
/// role and the join is not announced again (no second `member_joined` notice,
/// group state or kind:44100).
/// Mutation: delete the writer check in `join_channel_as_self` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_writer_rejoining_an_open_channel_is_not_announced_again() {
    use crate::handlers::side_effects::{join_channel_as_self, SelfJoinOutcome};
    let state = state().await;
    let tenant = community(&state, "group-state-writer-rejoin").await;
    let owner = Keys::generate();
    let writer = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    put_role(&state, &tenant, &owner, channel_id, &writer, "writer").await;

    let writer_hex = writer.public_key().to_hex();
    let announcements = || async {
        let notifications = state
            .db
            .count_events(
                buzz_db::Scope::Home(tenant.community()),
                &EventQuery {
                    kinds: Some(vec![buzz_core::kind::KIND_MEMBER_ADDED_NOTIFICATION as i32]),
                    p_tag_hex: Some(writer_hex.clone()),
                    global_only: true,
                    ..EventQuery::for_community(tenant.community())
                },
            )
            .await
            .expect("count 44100");
        let joined = state
            .db
            .query_events(
                buzz_db::Scope::Channel(tenant.community(), channel_id),
                &EventQuery {
                    kinds: Some(vec![40099]),
                    channel_id: Some(channel_id),
                    ..EventQuery::for_community(tenant.community())
                },
            )
            .await
            .expect("query 40099")
            .iter()
            .filter_map(|stored| {
                serde_json::from_str::<serde_json::Value>(&stored.event.content).ok()
            })
            .filter(|content| content["type"] == "member_joined" && content["target"] == writer_hex)
            .count();
        (notifications, joined)
    };
    let before = announcements().await;
    assert_eq!(before, (1, 1), "the grant announced itself once");

    for _ in 0..2 {
        let outcome =
            join_channel_as_self(&tenant, &state, channel_id, &writer.public_key().to_bytes())
                .await
                .expect("a writer's self-join");
        assert!(matches!(outcome, SelfJoinOutcome::AlreadyMember));
    }

    assert_eq!(announcements().await, before, "no repeated announcement");
    assert_eq!(
        state
            .db
            .get_member_role(
                buzz_db::Scope::Channel(tenant.community(), channel_id),
                &writer.public_key().to_bytes()
            )
            .await
            .expect("role")
            .as_deref(),
        Some("writer"),
        "the writer keeps its role"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_writer_counts_its_own_entry_only_where_its_token_reaches() {
    let state = state().await;
    let tenant = community(&state, "group-state-writer-self-count").await;
    let owner = Keys::generate();
    let writer = Keys::generate();
    let channel_a = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
    let channel_b = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
    put_role(&state, &tenant, &owner, channel_a, &writer, "writer").await;

    let own_entry: nostr::Filter = serde_json::from_value(serde_json::json!({
        "kinds": [39002],
        "#d": [channel_a.to_string()],
        "#p": [writer.public_key().to_hex()],
    }))
    .expect("filter");
    let count_scoped_to = |channels: Option<Vec<Uuid>>| {
        let (conn, mut rx) = test_conn(&tenant, &writer);
        if channels.is_some() {
            let mut auth = conn.auth_state.lock().expect("auth state");
            let crate::connection::AuthState::Authenticated(ctx) = &mut *auth else {
                panic!("test connection is authenticated");
            };
            ctx.channel_ids = channels;
        }
        let (state, filter) = (state.clone(), own_entry.clone());
        async move {
            crate::handlers::count::handle_count("c".into(), vec![filter], conn, state).await;
            let axum::extract::ws::Message::Text(text) = rx.try_recv().expect("COUNT reply") else {
                panic!("expected a text frame");
            };
            let reply: serde_json::Value = serde_json::from_str(&text).expect("relay frame");
            assert_eq!(reply[0], "COUNT", "{reply}");
            reply[2]["count"].as_u64().expect("count")
        }
    };

    assert_eq!(count_scoped_to(None).await, 1, "an unscoped token");
    assert_eq!(
        count_scoped_to(Some(vec![channel_a])).await,
        1,
        "a token scoped to the channel"
    );
    assert_eq!(
        count_scoped_to(Some(vec![channel_b])).await,
        0,
        "a token scoped to another channel must not learn the membership"
    );
}

/// When the create's channel can't be read after commit, the fallback makes
/// another channel with only the creator: the co-owner the create added is
/// not announced for it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_fallback_create_does_not_announce_the_co_owner() {
    let state = state().await;
    let tenant = community(&state, "group-state-fallback-co-owner").await;
    let (agent, owner) = (Keys::generate(), Keys::generate());
    let channel_id = Uuid::new_v4();
    let event = EventBuilder::new(Kind::Custom(9007), "")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["name", &format!("fallback-{}", channel_id.simple())]).unwrap(),
        ])
        .sign_with_keys(&agent)
        .expect("sign 9007");
    // No channel was stored for this event, so the lookup fails.
    crate::handlers::side_effects::handle_side_effects(
        &tenant,
        9007,
        &event,
        &state,
        None,
        Some(owner.public_key().to_bytes().to_vec()),
    )
    .await
    .expect("fallback create");
    let owner_hex = owner.public_key().to_hex();
    let notifications = state
        .db
        .count_events(
            buzz_db::Scope::Home(tenant.community()),
            &EventQuery {
                kinds: Some(vec![buzz_core::kind::KIND_MEMBER_ADDED_NOTIFICATION as i32]),
                p_tag_hex: Some(owner_hex.clone()),
                global_only: true,
                ..EventQuery::for_community(tenant.community())
            },
        )
        .await
        .expect("count 44100");
    assert_eq!(notifications, 0);
    let joined = state
        .db
        .query_events(
            buzz_db::Scope::Community(tenant.community()),
            &EventQuery {
                kinds: Some(vec![40099]),
                ..EventQuery::for_community(tenant.community())
            },
        )
        .await
        .expect("query 40099")
        .iter()
        .filter_map(|stored| serde_json::from_str::<serde_json::Value>(&stored.event.content).ok())
        .filter(|content| content["type"] == "member_joined" && content["target"] == owner_hex)
        .count();
    assert_eq!(joined, 0);
}
