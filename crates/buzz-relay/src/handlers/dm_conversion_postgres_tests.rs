//! Postgres-backed tests for making a group DM a private channel in place:
//! a kind:9002 with `["channel_type", "stream"]` that a person in the DM
//! signs (NOSTR.md, "DM conversion").

use std::sync::Arc;

use buzz_core::TenantContext;
use buzz_db::activity::{Query, RowKind, Select, DEFAULT_LIMIT};
use buzz_db::Scope;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{
    community, create_channel, group_state_tags, http_auth, req_event_ids, state,
};
use crate::handlers::ingest::{ingest_event, IngestError, IngestResult};
use crate::state::AppState;

fn hex(keys: &Keys) -> String {
    keys.public_key().to_hex()
}

fn sign(actor: &Keys, kind: u16, tags: &[Vec<String>]) -> Event {
    let tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag::parse(tag.clone()).expect("tag"))
        // A unique tag so identical commands are distinct events.
        .chain([Tag::parse(["client", &Uuid::new_v4().to_string()]).expect("tag")])
        .collect();
    EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags)
        .sign_with_keys(actor)
        .expect("sign")
}

/// Open a DM of `actor` and `others` (kind:41010) and return its id.
async fn open_dm(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    others: &[&Keys],
) -> Uuid {
    let tags: Vec<Vec<String>> = others.iter().map(|k| vec!["p".into(), hex(k)]).collect();
    let result = ingest_event(state, tenant, sign(actor, 41010, &tags), http_auth(actor))
        .await
        .expect("open DM");
    let json: serde_json::Value = serde_json::from_str(
        result
            .message
            .strip_prefix("response:")
            .unwrap_or_else(|| panic!("no response in {:?}", result.message)),
    )
    .expect("response json");
    json["channel_id"]
        .as_str()
        .expect("channel_id")
        .parse()
        .expect("uuid")
}

/// The tags of a conversion of `channel` to a channel named `name`.
fn conversion_tags(channel: Uuid, name: &str) -> Vec<Vec<String>> {
    vec![
        vec!["h".into(), channel.to_string()],
        vec!["name".into(), name.into()],
        vec!["about".into(), String::new()],
        vec!["channel_type".into(), "stream".into()],
    ]
}

async fn send(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: &Keys,
    event: Event,
) -> Result<IngestResult, IngestError> {
    ingest_event(state, tenant, event, http_auth(actor)).await
}

fn refused(result: Result<IngestResult, IngestError>, needle: &str) {
    match result {
        Err(IngestError::Rejected(message)) => {
            assert!(message.contains(needle), "{message:?} lacks {needle:?}")
        }
        Ok(result) if !result.accepted => {
            assert!(
                result.message.contains(needle),
                "{:?} lacks {needle:?}",
                result.message
            )
        }
        Ok(result) => panic!(
            "expected a refusal containing {needle:?}, got acceptance {:?}",
            result.message
        ),
        Err(other) => panic!("expected a refusal containing {needle:?}, got {other:?}"),
    }
}

async fn channel_type(state: &AppState, tenant: &TenantContext, channel: Uuid) -> String {
    state
        .db
        .get_channel(Scope::Channel(tenant.community(), channel))
        .await
        .expect("channel")
        .channel_type
}

async fn role_of(state: &AppState, tenant: &TenantContext, channel: Uuid, keys: &Keys) -> String {
    state
        .db
        .get_members(Scope::Channel(tenant.community(), channel))
        .await
        .expect("members")
        .into_iter()
        .find(|m| m.pubkey == keys.public_key().to_bytes())
        .map(|m| m.role)
        .expect("a member")
}

/// One read of `keys`'s activity list: the first page, or what changed since
/// `marker`.
async fn activity(
    state: &AppState,
    tenant: &TenantContext,
    keys: &Keys,
    marker: Option<buzz_db::activity::Marker>,
) -> buzz_db::activity::Page {
    let select = match marker {
        Some(marker) => Select::Since(marker),
        None => Select::Page {
            before: None,
            limit: DEFAULT_LIMIT,
        },
    };
    state
        .db
        .activity(
            tenant.community(),
            &keys.public_key(),
            state.config.buzz_v1_retention_seconds,
            &Query {
                kinds: RowKind::LIST.to_vec(),
                select,
            },
        )
        .await
        .expect("activity")
}

/// The DMs `keys`'s stored NIP-DV snapshot (kind:30622) hides.
async fn snapshot_hides(state: &AppState, tenant: &TenantContext, keys: &Keys) -> Vec<String> {
    let tags: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT tags FROM events WHERE community_id = $1 AND kind = $2 AND d_tag = $3 \
         AND deleted_at IS NULL ORDER BY created_at DESC LIMIT 1",
    )
    .bind(tenant.community().as_uuid())
    .bind(buzz_core::kind::KIND_DM_VISIBILITY as i32)
    .bind(hex(keys))
    .fetch_optional(state.db.pool())
    .await
    .expect("snapshot");
    let Some(serde_json::Value::Array(tags)) = tags else {
        return Vec::new();
    };
    tags.iter()
        .filter(|t| t[0] == "h")
        .filter_map(|t| t[1].as_str().map(str::to_string))
        .collect()
}

/// Make `agent` an agent owned by `owner`.
async fn make_agent(state: &AppState, tenant: &TenantContext, agent: &Keys, owner: &Keys) {
    let agent_bytes = agent.public_key().to_bytes();
    let owner_bytes = owner.public_key().to_bytes();
    for pk in [&agent_bytes, &owner_bytes] {
        state
            .db
            .ensure_user(Scope::Home(tenant.community()), pk)
            .await
            .expect("user");
    }
    state
        .db
        .set_agent_owner(Scope::Home(tenant.community()), &agent_bytes, &owner_bytes)
        .await
        .expect("owner");
}

/// A person in a group DM makes it a private channel in place, ending up as
/// if they had just created it: same id, members and privacy; the converter
/// owns it and everyone else is a member (an agent keeps its role); every
/// setting has a new private channel's default; a member who had hidden it
/// sees it again; its relay-signed metadata says `stream` and no longer
/// `hidden`; a member's activity list is rebuilt with a channel row; and
/// the same people now get a new DM. A resend is a duplicate, not a refusal.
/// Mutations: skip the type change, the role update, the agents' exception,
/// the unhide or the identity release in `convert_dm_in_transaction`, or the
/// conversion reset in the activity `since` read → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_person_converts_a_group_dm_in_place() {
    let state = state().await;
    let tenant = community(&state, "dm-convert").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let agent = Keys::generate();
    make_agent(&state, &tenant, &agent, &a).await;
    let dm = open_dm(&state, &tenant, &a, &[&b, &c, &agent]).await;
    // C's activity list, read before the conversion.
    let marker = activity(&state, &tenant, &c, None)
        .await
        .marker
        .expect("marker");

    // B hides the DM.
    let hide = sign(&b, 41012, &[vec!["h".into(), dm.to_string()]]);
    send(&state, &tenant, &b, hide).await.expect("hide");
    assert_eq!(
        state
            .db
            .list_hidden_dms(Scope::User(tenant.community(), b.public_key()))
            .await
            .expect("hidden"),
        vec![dm],
        "B hid the DM"
    );

    let conversion = sign(&a, 9002, &conversion_tags(dm, "Launch planning"));
    let result = send(&state, &tenant, &a, conversion.clone())
        .await
        .expect("convert");
    assert!(result.accepted, "{:?}", result.message);

    let channel = state
        .db
        .get_channel(Scope::Channel(tenant.community(), dm))
        .await
        .expect("channel");
    assert_eq!(channel.channel_type, "stream");
    assert_eq!(channel.visibility, "private");
    assert_eq!(channel.name, "Launch planning");
    assert_eq!(role_of(&state, &tenant, dm, &a).await, "owner");
    assert_eq!(role_of(&state, &tenant, dm, &b).await, "member");
    assert_eq!(role_of(&state, &tenant, dm, &c).await, "member");
    assert_eq!(role_of(&state, &tenant, dm, &agent).await, "member");
    // A new private channel's defaults.
    assert!(!channel.admin_adds);
    assert_eq!(channel.join_role, "member");
    assert!(!channel.unlisted);
    assert!(!channel.auto_join);
    assert!(channel.ttl_seconds.is_none());
    assert!(channel.labels.is_empty());
    assert!(
        state
            .db
            .list_hidden_dms(Scope::User(tenant.community(), b.public_key()))
            .await
            .expect("hidden")
            .is_empty(),
        "B sees the channel again"
    );
    assert!(
        snapshot_hides(&state, &tenant, &b).await.is_empty(),
        "B's stored snapshot no longer hides it"
    );

    let metadata = group_state_tags(&state, &tenant, dm, 39000).await;
    assert!(
        metadata
            .iter()
            .any(|t| t[0] == "t" && t.get(1).map(String::as_str) == Some("stream")),
        "{metadata:?}"
    );
    assert!(!metadata.iter().any(|t| t[0] == "hidden"), "{metadata:?}");
    let admins = group_state_tags(&state, &tenant, dm, 39001).await;
    let listed: Vec<&String> = admins
        .iter()
        .filter(|t| t[0] == "p")
        .filter_map(|t| t.get(1))
        .collect();
    assert_eq!(listed, vec![&hex(&a)], "the converter is the only admin");
    let members = group_state_tags(&state, &tenant, dm, 39002).await;
    for keys in [&a, &b, &c, &agent] {
        assert!(
            members
                .iter()
                .any(|t| t[0] == "p" && t.get(1) == Some(&hex(keys))),
            "{members:?} lists {}",
            hex(keys)
        );
    }

    // Clients read the stored conversion back: any member by its id (the
    // conversion line's proof), and the converter by author and channel (to
    // learn its id after an uncertain result).
    let conversion_id = conversion.id.to_hex();
    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &c,
            serde_json::json!({"ids": [conversion_id]})
        )
        .await,
        vec![conversion_id.clone()],
        "a member reads the conversion by id"
    );
    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &a,
            serde_json::json!({"authors": [hex(&a)], "kinds": [9002], "#h": [dm.to_string()]}),
        )
        .await,
        vec![conversion_id],
        "the converter finds their conversion by author and channel"
    );

    // C's list is rebuilt: `removed` would drop the conversation's threads
    // and mentions with the DM row. Page one lists the channel, not the DM.
    let page = activity(&state, &tenant, &c, Some(marker)).await;
    assert!(page.reset, "a conversion resets the list");
    let page = activity(&state, &tenant, &c, None).await;
    let kinds: Vec<RowKind> = page
        .rows
        .iter()
        .filter(|row| row.id == dm.to_string())
        .map(|row| row.kind)
        .collect();
    assert_eq!(kinds, [RowKind::Channel], "{:?}", page.rows);

    // The same people now get a new, empty DM.
    let again = open_dm(&state, &tenant, &a, &[&b, &c, &agent]).await;
    assert_ne!(again, dm, "the channel is no longer these people's DM");
    assert_eq!(channel_type(&state, &tenant, again).await, "dm");

    let resend = send(&state, &tenant, &a, conversion).await.expect("resend");
    assert!(resend.accepted, "{:?}", resend.message);
    assert!(
        resend.message.starts_with("duplicate"),
        "{:?}",
        resend.message
    );
}

/// Every fence on the conversion refuses the event, stores nothing and leaves
/// the DM a DM: a 1:1 DM, a sender outside the DM, an agent in it, a value
/// other than `stream`, another metadata tag beside it, no name, a channel
/// that is not a DM, and the relay's moderation DM.
/// Mutation: drop any one check in `validate_dm_conversion` or
/// `convert_dm_in_transaction` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn conversion_fences_refuse() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-fence").await;
    let (a, b, c, outsider) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let agent = Keys::generate();
    make_agent(&state, &tenant, &agent, &a).await;

    let one_to_one = open_dm(&state, &tenant, &a, &[&b]).await;
    refused(
        send(
            &state,
            &tenant,
            &a,
            sign(&a, 9002, &conversion_tags(one_to_one, "Pair")),
        )
        .await,
        "at least 3 members",
    );
    assert_eq!(channel_type(&state, &tenant, one_to_one).await, "dm");

    let group = open_dm(&state, &tenant, &a, &[&b, &c, &agent]).await;
    refused(
        send(
            &state,
            &tenant,
            &outsider,
            sign(&outsider, 9002, &conversion_tags(group, "X")),
        )
        .await,
        "not a member",
    );
    refused(
        send(
            &state,
            &tenant,
            &agent,
            sign(&agent, 9002, &conversion_tags(group, "X")),
        )
        .await,
        "only a person",
    );
    let mut forum = conversion_tags(group, "X");
    forum[3][1] = "forum".into();
    refused(
        send(&state, &tenant, &a, sign(&a, 9002, &forum)).await,
        "can only change to \"stream\"",
    );
    let mut opened = conversion_tags(group, "X");
    opened.push(vec!["visibility".into(), "open".into()]);
    refused(
        send(&state, &tenant, &a, sign(&a, 9002, &opened)).await,
        "cannot also change visibility",
    );
    let mut unnamed = conversion_tags(group, "X");
    unnamed.remove(1);
    refused(
        send(&state, &tenant, &a, sign(&a, 9002, &unnamed)).await,
        "must name the channel",
    );
    assert_eq!(channel_type(&state, &tenant, group).await, "dm");

    let stream = create_channel(&state, &tenant, &a, &[]).await;
    refused(
        send(
            &state,
            &tenant,
            &a,
            sign(&a, 9002, &conversion_tags(stream, "X")),
        )
        .await,
        "only a DM can become a channel",
    );

    // The relay's moderation DM: the relay, a person and two more people.
    let relay = state.relay_keypair.public_key().to_bytes();
    let (pa, pb, pc) = (
        a.public_key().to_bytes(),
        b.public_key().to_bytes(),
        c.public_key().to_bytes(),
    );
    let (moderation, _) = state
        .db
        .create_dm(
            Scope::Home(tenant.community()),
            &[relay.as_slice(), &pa, &pb, &pc],
            &relay,
            false,
            &|_: &str, _: &[u8]| Ok(()),
        )
        .await
        .expect("moderation DM");
    refused(
        send(
            &state,
            &tenant,
            &a,
            sign(&a, 9002, &conversion_tags(moderation.id, "X")),
        )
        .await,
        "cannot be changed",
    );
    assert_eq!(channel_type(&state, &tenant, moderation.id).await, "dm");

    let archived = open_dm(&state, &tenant, &b, &[&c, &outsider]).await;
    sqlx::query("UPDATE channels SET archived_at = NOW() WHERE id = $1")
        .bind(archived)
        .execute(state.db.pool())
        .await
        .expect("archive");
    refused(
        send(
            &state,
            &tenant,
            &b,
            sign(&b, 9002, &conversion_tags(archived, "X")),
        )
        .await,
        "archived",
    );
    assert_eq!(channel_type(&state, &tenant, archived).await, "dm");
}

/// Two people converting the same DM at once: one converts it, and the other
/// gets a refusal (`invalid:`), not a retryable failure (`error:`).
/// Mutation: let `locked_dm_members`'s "not a DM" through unmapped in
/// `convert_dm_in_transaction` → RED whenever both reach the store.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_second_conversion_at_once_is_refused() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-race").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    let by_b = sign(&b, 9002, &conversion_tags(dm, "From B"));
    let by_c = sign(&c, 9002, &conversion_tags(dm, "From C"));
    let (first, second) = tokio::join!(
        send(&state, &tenant, &b, by_b),
        send(&state, &tenant, &c, by_c)
    );
    let (won, lost) = match (&first, &second) {
        (Ok(result), _) if result.accepted => (b, second),
        (_, Ok(result)) if result.accepted => (c, first),
        _ => {
            let describe = |r: &Result<IngestResult, IngestError>| match r {
                Ok(result) => result.message.clone(),
                Err(error) => format!("{error:?}"),
            };
            panic!(
                "neither conversion landed: {} / {}",
                describe(&first),
                describe(&second)
            )
        }
    };
    refused(lost, "only a DM can become a channel");
    assert_eq!(channel_type(&state, &tenant, dm).await, "stream");
    assert_eq!(role_of(&state, &tenant, dm, &won).await, "owner");
}

/// A converter whose clock lags signs a conversion with an old `created_at`
/// (ingest accepts up to 15 minutes either way). A member's activity list read
/// since just before it still resets: the read goes by when the relay
/// received it.
/// Mutation: filter `converted_since` on `e.created_at >= since` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_conversion_with_a_lagging_clock_still_reaches_activity() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-skew").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    let marker = activity(&state, &tenant, &c, None)
        .await
        .marker
        .expect("marker");

    let lagging = nostr::Timestamp::from(nostr::Timestamp::now().as_secs() - 600);
    let tags: Vec<Tag> = conversion_tags(dm, "Lagging clock")
        .into_iter()
        .map(|tag| Tag::parse(tag).expect("tag"))
        .collect();
    let conversion = EventBuilder::new(Kind::Custom(9002), "")
        .tags(tags)
        .custom_created_at(lagging)
        .sign_with_keys(&a)
        .expect("sign");
    let result = send(&state, &tenant, &a, conversion)
        .await
        .expect("convert");
    assert!(result.accepted, "{:?}", result.message);

    let page = activity(&state, &tenant, &c, Some(marker)).await;
    assert!(page.reset, "the lagging conversion resets the list");
}

/// A member's visibility snapshot commits with the conversion, or neither
/// does: if it cannot be stored, the DM stays a DM, still hidden, and a resend
/// converts it then. A resend could repair nothing once the conversion had
/// committed, as a duplicate changes nothing.
///
/// Mutation: write the snapshots after the conversion commits → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_conversion_whose_snapshot_fails_changes_nothing() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-snapshot").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    let hide = sign(&b, 41012, &[vec!["h".into(), dm.to_string()]]);
    send(&state, &tenant, &b, hide).await.expect("hide");
    assert_eq!(snapshot_hides(&state, &tenant, &b).await, [dm.to_string()]);

    // The trigger skips B's snapshot insert, so its replacement reports it did
    // not land.
    let refuse = format!("refuse_dm_snapshot_{}", Uuid::new_v4().simple());
    let pool = state.db.pool();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {refuse}() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RETURN NULL; END $$; \
         CREATE TRIGGER {refuse} BEFORE INSERT ON events FOR EACH ROW \
         WHEN (NEW.kind = {} AND NEW.d_tag = '{}') \
         EXECUTE FUNCTION {refuse}();",
        buzz_core::kind::KIND_DM_VISIBILITY,
        hex(&b)
    )))
    .execute(pool)
    .await
    .expect("install snapshot refusal");
    let conversion = sign(&a, 9002, &conversion_tags(dm, "Launch planning"));
    let failed = send(&state, &tenant, &a, conversion.clone()).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER {refuse} ON events; DROP FUNCTION {refuse}();"
    )))
    .execute(pool)
    .await
    .expect("remove snapshot refusal");
    assert!(
        !matches!(&failed, Ok(result) if result.accepted),
        "converted without B's snapshot"
    );
    assert_eq!(channel_type(&state, &tenant, dm).await, "dm");
    assert_eq!(snapshot_hides(&state, &tenant, &b).await, [dm.to_string()]);

    let resent = send(&state, &tenant, &a, conversion).await.expect("resend");
    assert!(
        resent.accepted && !resent.message.starts_with("duplicate"),
        "resend: {}",
        resent.message
    );
    assert_eq!(channel_type(&state, &tenant, dm).await, "stream");
    assert!(snapshot_hides(&state, &tenant, &b).await.is_empty());
}
