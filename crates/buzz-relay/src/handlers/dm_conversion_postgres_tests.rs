//! Postgres-backed tests for making a group DM a private channel in place:
//! a kind:9002 with `["channel_type", "stream"]` that a person in the DM
//! signs (NOSTR.md, "DM conversion").

use std::sync::Arc;

use buzz_core::TenantContext;
use buzz_db::activity::{Query, RowKind, Select, DEFAULT_LIMIT};
use buzz_db::Scope;
use nostr::{Event, EventBuilder, JsonUtil, Keys, Kind, Tag, Timestamp};
use uuid::Uuid;

use super::group_state_postgres_tests::{
    community, create_channel, group_state_tags, http_auth, req_event_ids, state,
};
use super::membership_notice_postgres_tests::subscribe;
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

/// The converter's kind:9 notice for converting `channel` to `name`.
fn notice(actor: &Keys, channel: Uuid, name: &str) -> Event {
    notice_with(
        actor,
        &format!("I changed this conversation to a private channel: {name}"),
        &[
            vec!["h".into(), channel.to_string()],
            vec!["conversion".into(), name.into()],
        ],
    )
}

fn notice_with(actor: &Keys, content: &str, tags: &[Vec<String>]) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .tags(tags.iter().map(|tag| Tag::parse(tag.clone()).expect("tag")))
        .sign_with_keys(actor)
        .expect("sign")
}

/// A conversion with `tags` that carries `notice` and names it in its `e` tag.
fn conversion_with(
    actor: &Keys,
    tags: &[Vec<String>],
    notice: &Event,
    created_at: Option<Timestamp>,
) -> Event {
    let tags: Vec<Tag> = tags
        .iter()
        .cloned()
        .chain([vec!["e".into(), notice.id.to_hex()]])
        .map(|tag| Tag::parse(tag).expect("tag"))
        .collect();
    let mut builder = EventBuilder::new(Kind::Custom(9002), notice.as_json()).tags(tags);
    if let Some(at) = created_at {
        builder = builder.custom_created_at(at);
    }
    builder.sign_with_keys(actor).expect("sign")
}

/// `actor`'s conversion of `channel` to a channel named `name`, with its notice.
fn convert(actor: &Keys, channel: Uuid, name: &str) -> Event {
    conversion_with(
        actor,
        &conversion_tags(channel, name),
        &notice(actor, channel, name),
        None,
    )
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

/// The marker of a first page of `keys`'s activity list read now.
async fn marker(
    state: &AppState,
    tenant: &TenantContext,
    keys: &Keys,
) -> buzz_db::activity::Marker {
    activity(state, tenant, keys, None)
        .await
        .marker
        .expect("marker")
}

/// `marker`, taken before a conversion, makes `keys`'s next read reset, and a
/// marker taken after that does not.
async fn assert_resets_once(
    state: &AppState,
    tenant: &TenantContext,
    keys: &Keys,
    before: buzz_db::activity::Marker,
) {
    let page = activity(state, tenant, keys, Some(before)).await;
    assert!(page.reset, "a marker from before the conversion resets");
    let after = marker(state, tenant, keys).await;
    let page = activity(state, tenant, keys, Some(after)).await;
    assert!(!page.reset, "a marker from after the conversion does not");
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
/// active members in `conversion_roster` → RED.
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
    let marker = marker(&state, &tenant, &c).await;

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

    let conversion = convert(&a, dm, "Launch planning");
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
    let fresh = page.marker.expect("marker");
    let kinds: Vec<RowKind> = page
        .rows
        .iter()
        .filter(|row| row.id == dm.to_string())
        .map(|row| row.kind)
        .collect();
    assert_eq!(kinds, [RowKind::Channel], "{:?}", page.rows);
    let page = activity(&state, &tenant, &c, Some(fresh)).await;
    assert!(!page.reset, "a conversion resets the list once");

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
        send(&state, &tenant, &a, convert(&a, one_to_one, "Pair")).await,
        "at least 3 members",
    );
    assert_eq!(channel_type(&state, &tenant, one_to_one).await, "dm");

    let group = open_dm(&state, &tenant, &a, &[&b, &c, &agent]).await;
    refused(
        send(&state, &tenant, &outsider, convert(&outsider, group, "X")).await,
        "not a member",
    );
    refused(
        send(&state, &tenant, &agent, convert(&agent, group, "X")).await,
        "only a person",
    );
    let mut forum = conversion_tags(group, "X");
    forum[3][1] = "forum".into();
    refused(
        send(
            &state,
            &tenant,
            &a,
            conversion_with(&a, &forum, &notice(&a, group, "X"), None),
        )
        .await,
        "can only change to \"stream\"",
    );
    let mut opened = conversion_tags(group, "X");
    opened.push(vec!["visibility".into(), "open".into()]);
    refused(
        send(
            &state,
            &tenant,
            &a,
            conversion_with(&a, &opened, &notice(&a, group, "X"), None),
        )
        .await,
        "cannot also change visibility",
    );
    let mut unnamed = conversion_tags(group, "X");
    unnamed.remove(1);
    refused(
        send(
            &state,
            &tenant,
            &a,
            conversion_with(&a, &unnamed, &notice(&a, group, "X"), None),
        )
        .await,
        "must name the channel",
    );
    assert_eq!(channel_type(&state, &tenant, group).await, "dm");

    let stream = create_channel(&state, &tenant, &a, &[]).await;
    refused(
        send(&state, &tenant, &a, convert(&a, stream, "X")).await,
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
        send(&state, &tenant, &a, convert(&a, moderation.id, "X")).await,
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
        send(&state, &tenant, &b, convert(&b, archived, "X")).await,
        "archived",
    );
    assert_eq!(channel_type(&state, &tenant, archived).await, "dm");
}

/// Two people converting the same DM at once: one converts it, and the other
/// gets a refusal (`invalid:`), not a retryable failure (`error:`).
/// Mutation: return a retryable error when `convert_dm_in_transaction`
/// reads a stream under the lock → RED whenever both reach the store.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_second_conversion_at_once_is_refused() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-race").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    let by_b = convert(&b, dm, "From B");
    let by_c = convert(&c, dm, "From C");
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

/// A member removed after a conversion their client never saw still has the
/// DM's row cached, and `removed` reports the channel's new kind, so their
/// next read rebuilds the list, once, rather than leave the DM behind.
///
/// Mutation: reset only the converter → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_member_removed_after_a_conversion_rebuilds_the_list() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-departure").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    let marker = marker(&state, &tenant, &c).await;

    let result = send(&state, &tenant, &a, convert(&a, dm, "Launch planning"))
        .await
        .expect("convert");
    assert!(result.accepted, "{:?}", result.message);
    let remove = sign(
        &a,
        9001,
        &[vec!["h".into(), dm.to_string()], vec!["p".into(), hex(&c)]],
    );
    let result = send(&state, &tenant, &a, remove).await.expect("remove C");
    assert!(result.accepted, "{:?}", result.message);

    assert_resets_once(&state, &tenant, &c, marker).await;
}

/// Someone who left the DM before it was converted, and has not read since,
/// still lists it, and would be told a channel was removed, not a DM. So a
/// conversion resets them too, once. It leaves alone someone who left longer
/// ago than a marker lives: any marker they hold is newer than their
/// departure or has expired.
///
/// Mutations: reset only the active members in
/// `conversion_roster` → RED for C; drop its time window → RED
/// for D.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_member_who_left_before_a_conversion_rebuilds_the_list() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-left").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let (d, e) = (Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c, &d, &e]).await;
    let c_marker = marker(&state, &tenant, &c).await;
    for leaver in [&c, &d] {
        let leave = sign(leaver, 9022, &[vec!["h".into(), dm.to_string()]]);
        let result = send(&state, &tenant, leaver, leave).await.expect("leave");
        assert!(result.accepted, "{:?}", result.message);
    }
    sqlx::query(
        "UPDATE channel_members SET removed_at = NOW() - INTERVAL '31 days' \
         WHERE channel_id = $1 AND pubkey = $2",
    )
    .bind(dm)
    .bind(d.public_key().to_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .expect("backdate D's departure");
    let d_marker = marker(&state, &tenant, &d).await;

    let result = send(&state, &tenant, &a, convert(&a, dm, "Launch planning"))
        .await
        .expect("convert");
    assert!(result.accepted, "{:?}", result.message);

    assert_resets_once(&state, &tenant, &c, c_marker).await;
    let page = activity(&state, &tenant, &d, Some(d_marker)).await;
    assert!(!page.reset, "D left before any live marker was issued");
}

/// Count every membership, even an agent or an expired departure. At the
/// limit the same command must reset every eligible account, without a cutoff.
/// Mutations: filter expired rows before LIMIT, read only LIMIT rows, refuse
/// at equality, or omit any member from the reset → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn conversion_at_the_membership_limit_resets_every_account() {
    use buzz_db::channel::{ChannelMetadataEdit, ChannelUpdate, DmConversionRequest};
    use buzz_db::dm::MAX_DM_CONVERSION_MEMBERS as LIMIT;

    let state = state().await;
    let tenant = community(&state, "dm-convert-limit").await;
    let (a, b, agent) = (Keys::generate(), Keys::generate(), Keys::generate());
    make_agent(&state, &tenant, &agent, &a).await;
    let dm = open_dm(&state, &tenant, &a, &[&b, &agent]).await;
    let pool = state.db.pool();
    // Three active members, LIMIT - 3 recent departures and one older one.
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, joined_at, removed_at)
         SELECT $1, $2, decode(lpad(to_hex(n), 64, '0'), 'hex'), NOW() - INTERVAL '40 days',
                NOW() - CASE WHEN n = 0 THEN INTERVAL '31 days' ELSE INTERVAL '1 day' END
         FROM generate_series(0, $3::int) n",
    )
    .bind(tenant.community().as_uuid())
    .bind(dm)
    .bind((LIMIT - 3) as i32)
    .execute(pool)
    .await
    .expect("membership history");
    // Existing accounts contend with read marks. Prepare them outside the timer.
    sqlx::query(
        "INSERT INTO personal_read_accounts (community_id, actor, started_at)
         SELECT community_id, pubkey, NOW() FROM channel_members WHERE channel_id = $1
         ON CONFLICT DO NOTHING",
    )
    .bind(dm)
    .execute(pool)
    .await
    .expect("accounts");
    let resets = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM channel_members m JOIN personal_read_accounts a
             ON (a.community_id, a.actor) = (m.community_id, m.pubkey)
             WHERE m.channel_id = $1 AND a.reset_seq > 0",
        )
        .bind(dm)
        .fetch_one(pool)
        .await
        .expect("reset count")
    };

    let name = "Launch planning";
    let notice = notice(&a, dm, name);
    let command = conversion_with(&a, &conversion_tags(dm, name), &notice, None);
    refused(
        send(&state, &tenant, &a, command.clone()).await,
        &format!("invalid: this conversation has had more than {LIMIT} members over time, so it can't become a channel"),
    );
    assert_eq!(channel_type(&state, &tenant, dm).await, "dm");
    assert_eq!(stored_copies(&state, &command).await, 0);
    assert_eq!(stored_copies(&state, &notice).await, 0);
    assert_eq!(resets().await, 0);

    sqlx::query("DELETE FROM channel_members WHERE channel_id = $1 AND pubkey = $2")
        .bind(dm)
        .bind(&[0u8; 32][..])
        .execute(pool)
        .await
        .expect("remove only the expired departure");
    let edit = ChannelMetadataEdit {
        columns: ChannelUpdate {
            name: Some(name.into()),
            description: Some(String::new()),
            ..Default::default()
        },
        convert_dm: Some(DmConversionRequest {
            relay_keys: state.relay_keypair.clone(),
            notice,
            mentionable_groups: state.config.mentionable_groups,
        }),
        ..Default::default()
    };
    // Time checkout through commit, an upper bound on account lock duration.
    // Report the measurement without making CI speed a pass/fail condition.
    let start = std::time::Instant::now();
    let write = state
        .db
        .apply_channel_metadata_event(Scope::Channel(tenant.community(), dm), &command, edit, &[])
        .await
        .expect("convert at the limit");
    eprintln!(
        "DM conversion at {LIMIT} accounts, checkout through commit: {:.3} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(write.converted.expect("conversion").members.len(), 3);
    assert_eq!(channel_type(&state, &tenant, dm).await, "stream");
    assert_eq!(resets().await, LIMIT as i64);
}

/// The resets commit with the conversion, or neither does: a conversion that
/// fails at its commit resets nobody and leaves the DM a DM, and a resend
/// converts it and resets them then.
///
/// Mutation: call `force_reset` on its own transaction,
/// before or after the conversion's → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_conversion_resets_nobody() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-reset-fails").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    let b_marker = marker(&state, &tenant, &b).await;
    let c_marker = marker(&state, &tenant, &c).await;

    // Deferred, so it fails the transaction at its commit, after every reset.
    let refuse = format!("refuse_dm_reset_{}", Uuid::new_v4().simple());
    let pool = state.db.pool();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {refuse}() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused reset'; END $$; \
         CREATE CONSTRAINT TRIGGER {refuse} AFTER UPDATE ON personal_read_accounts \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
         WHEN (NEW.actor = '\\x{}'::bytea) EXECUTE FUNCTION {refuse}();",
        hex(&c)
    )))
    .execute(pool)
    .await
    .expect("install reset refusal");
    let conversion = convert(&a, dm, "Launch planning");
    let failed = send(&state, &tenant, &a, conversion.clone()).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER {refuse} ON personal_read_accounts; DROP FUNCTION {refuse}();"
    )))
    .execute(pool)
    .await
    .expect("remove reset refusal");
    assert!(
        !matches!(&failed, Ok(result) if result.accepted),
        "converted without C's reset"
    );
    assert_eq!(channel_type(&state, &tenant, dm).await, "dm");
    for (keys, marker) in [(&b, b_marker), (&c, c_marker)] {
        let page = activity(&state, &tenant, keys, Some(marker)).await;
        assert!(!page.reset, "a failed conversion resets nobody");
    }

    let resent = send(&state, &tenant, &a, conversion).await.expect("resend");
    assert!(
        resent.accepted && !resent.message.starts_with("duplicate"),
        "resend: {}",
        resent.message
    );
    assert_resets_once(&state, &tenant, &b, b_marker).await;
    assert_resets_once(&state, &tenant, &c, c_marker).await;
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
    let conversion = convert(&a, dm, "Launch planning");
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

/// The channel type the live relay-signed kind:39000 of `channel` publishes:
/// its first `t` tag.
async fn stored_group_type(state: &AppState, channel: Uuid) -> String {
    let tags: serde_json::Value = sqlx::query_scalar(
        "SELECT tags FROM events WHERE channel_id = $1 AND kind = 39000 \
         AND deleted_at IS NULL ORDER BY created_at DESC LIMIT 1",
    )
    .bind(channel)
    .fetch_one(state.db.pool())
    .await
    .expect("stored 39000");
    tags.as_array()
        .into_iter()
        .flatten()
        .find(|tag| tag[0] == "t")
        .and_then(|tag| tag[1].as_str())
        .expect("a t tag")
        .to_owned()
}

/// How many copies of `notice` are stored.
async fn stored_copies(state: &AppState, notice: &Event) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE id = $1 AND deleted_at IS NULL")
        .bind(notice.id.as_bytes().as_slice())
        .fetch_one(state.db.pool())
        .await
        .expect("count notice")
}

/// The 39000-39002 are stored in the conversion's transaction, so a
/// committed conversion never leaves the stored 39000 saying DM. If one of
/// them cannot be stored, nothing commits: the DM stays a DM with no notice,
/// and a resend converts it, with one notice and a 39000 that says stream.
///
/// Mutation: store the group lists after the conversion commits → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_conversion_whose_group_metadata_fails_changes_nothing() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-metadata").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    assert_eq!(stored_group_type(&state, dm).await, "dm");

    // The trigger skips this channel's 39000 insert, so its replacement
    // reports it did not land.
    let refuse = format!("refuse_dm_metadata_{}", Uuid::new_v4().simple());
    let pool = state.db.pool();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {refuse}() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RETURN NULL; END $$; \
         CREATE TRIGGER {refuse} BEFORE INSERT ON events FOR EACH ROW \
         WHEN (NEW.kind = 39000 AND NEW.channel_id = '{dm}') \
         EXECUTE FUNCTION {refuse}();"
    )))
    .execute(pool)
    .await
    .expect("install metadata refusal");
    let conversion = convert(&a, dm, "Launch planning");
    let notice = Event::from_json(&conversion.content).expect("notice");
    let failed = send(&state, &tenant, &a, conversion.clone()).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER {refuse} ON events; DROP FUNCTION {refuse}();"
    )))
    .execute(pool)
    .await
    .expect("remove metadata refusal");
    assert!(
        !matches!(&failed, Ok(result) if result.accepted),
        "converted without its 39000"
    );
    assert_eq!(channel_type(&state, &tenant, dm).await, "dm");
    assert_eq!(stored_group_type(&state, dm).await, "dm");
    assert_eq!(
        stored_copies(&state, &notice).await,
        0,
        "notice without a conversion"
    );

    let resent = send(&state, &tenant, &a, conversion.clone())
        .await
        .expect("resend");
    assert!(
        resent.accepted && !resent.message.starts_with("duplicate"),
        "resend: {}",
        resent.message
    );
    assert_eq!(channel_type(&state, &tenant, dm).await, "stream");
    assert_eq!(stored_group_type(&state, dm).await, "stream");
    assert_eq!(stored_copies(&state, &notice).await, 1);

    let again = send(&state, &tenant, &a, conversion)
        .await
        .expect("second resend");
    assert!(
        again.message.starts_with("duplicate"),
        "second resend: {}",
        again.message
    );
    assert_eq!(stored_copies(&state, &notice).await, 1);
}

/// The converter's notice is an ordinary channel message, stored with the
/// conversion: members get it live, read it back, see it as the channel's
/// unread preview, and find the conversion that carried it by `#e` and `#h`.
/// A resend of the conversion is a duplicate and stores the notice once.
///
/// The 39000 that says the DM is a channel reaches a member's connection
/// before the notice, since clients alert by the channel's type at arrival.
///
/// Mutation: skip the notice's fan-out after commit, dispatch it apart from
/// the 39000, or store it outside the conversion's transaction → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_conversion_notice_is_an_ordinary_message_stored_once() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-notice").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    // C's first read starts unread tracking; nothing older is ever unread.
    activity(&state, &tenant, &c, None).await;
    let mut live = subscribe(
        &state,
        &tenant,
        &c,
        serde_json::json!({"kinds": [9, 39000]}),
        Some(dm),
    );

    let name = "Launch planning";
    let notice = notice(&a, dm, name);
    let conversion = conversion_with(&a, &conversion_tags(dm, name), &notice, None);
    let result = send(&state, &tenant, &a, conversion.clone())
        .await
        .expect("convert");
    assert!(result.accepted, "{:?}", result.message);
    let notice_id = notice.id.to_hex();

    // Delivery runs after commit; wait for the notice, then for any late
    // frame, so a second copy would show.
    let mut delivered: Vec<(u64, String)> = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let wait = if delivered.iter().any(|(_, id)| *id == notice_id) {
            std::time::Duration::from_millis(200)
        } else {
            deadline.saturating_duration_since(tokio::time::Instant::now())
        };
        let Ok(Some(frame)) = tokio::time::timeout(wait, live.recv()).await else {
            break;
        };
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("relay frame");
        if message[0] == "EVENT" {
            delivered.push((
                message[2]["kind"].as_u64().expect("kind"),
                message[2]["id"].as_str().expect("id").to_owned(),
            ));
        }
    }
    let notices: Vec<usize> = delivered
        .iter()
        .enumerate()
        .filter(|(_, (kind, _))| *kind == 9)
        .map(|(at, _)| at)
        .collect();
    assert_eq!(
        notices.len(),
        1,
        "C gets the notice live once: {delivered:?}"
    );
    assert_eq!(delivered[notices[0]].1, notice_id);
    // C's app decides how to alert by the channel's type when the notice
    // arrives, so the 39000 saying it is a channel comes first.
    let metadata = delivered
        .iter()
        .position(|(kind, _)| *kind == 39000)
        .expect("C gets the new 39000 live");
    assert!(
        metadata < notices[0],
        "the 39000 arrives before the notice: {delivered:?}"
    );

    let messages = serde_json::json!({"kinds": [9], "#h": [dm.to_string()]});
    assert_eq!(
        req_event_ids(&state, &tenant, &c, messages.clone()).await,
        std::slice::from_ref(&notice_id),
        "C reads the notice back"
    );
    // The conversion line's proof: the stored conversion that carried it.
    assert_eq!(
        req_event_ids(
            &state,
            &tenant,
            &b,
            serde_json::json!({
                "kinds": [9002], "#e": [notice_id], "#h": [dm.to_string()], "limit": 5
            }),
        )
        .await,
        [conversion.id.to_hex()],
        "a member finds the conversion by its notice"
    );

    let page = activity(&state, &tenant, &c, None).await;
    let row = page
        .rows
        .iter()
        .find(|row| row.id == dm.to_string())
        .expect("C lists the channel");
    assert_eq!(row.kind, RowKind::Channel);
    assert!(row.unread, "the notice is unread for C");
    assert_eq!(
        row.preview.as_ref().map(|preview| preview.id.as_str()),
        Some(notice_id.as_str()),
        "the notice is the channel's preview"
    );

    let resend = send(&state, &tenant, &a, conversion).await.expect("resend");
    assert!(
        resend.accepted && resend.message.starts_with("duplicate"),
        "{:?}",
        resend.message
    );
    assert_eq!(
        req_event_ids(&state, &tenant, &c, messages).await,
        [notice_id],
        "the resend stores the notice once"
    );
}

/// The 9002 with `content` and `tags`, signed by `actor`.
fn conversion_raw(actor: &Keys, tags: &[Vec<String>], content: &str) -> Event {
    EventBuilder::new(Kind::Custom(9002), content)
        .tags(tags.iter().map(|tag| Tag::parse(tag.clone()).expect("tag")))
        .sign_with_keys(actor)
        .expect("sign")
}

/// Every fence on the notice refuses the conversion and leaves the DM a DM:
/// no `e` tag or two, an `e` naming another event, content that is not the
/// signed notice, a notice of another kind or signer, any tag beside `h` and
/// `conversion`, another channel or name, empty, oversize or `nostr:` content,
/// a clock too far off, and a notice already stored.
///
/// Mutation: drop any one check in `dm_conversion_notice` or
/// `validate_dm_conversion` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn conversion_notice_fences_refuse() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-notice-fence").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    let name = "X";
    let tags = conversion_tags(dm, name);
    let good = notice(&a, dm, name);
    let h = vec!["h".to_string(), dm.to_string()];
    let named = vec!["conversion".to_string(), name.to_string()];
    let carry = |notice: &Event| conversion_with(&a, &tags, notice, None);
    let text = "I changed this conversation to a private channel: X";

    let mut cases: Vec<(Event, &str)> = Vec::new();
    cases.push((
        conversion_raw(&a, &tags, &good.as_json()),
        "exactly one e tag",
    ));
    let mut twice = tags.clone();
    twice.push(vec!["e".into(), good.id.to_hex()]);
    twice.push(vec!["e".into(), good.id.to_hex()]);
    cases.push((
        conversion_raw(&a, &twice, &good.as_json()),
        "exactly one e tag",
    ));
    let other = notice_with(&a, "another", &[h.clone(), named.clone()]);
    let mut elsewhere = tags.clone();
    elsewhere.push(vec!["e".into(), other.id.to_hex()]);
    cases.push((
        conversion_raw(&a, &elsewhere, &good.as_json()),
        "must name the conversion notice",
    ));
    let mut empty = tags.clone();
    empty.push(vec!["e".into(), good.id.to_hex()]);
    cases.push((conversion_raw(&a, &empty, ""), "carries its notice"));
    let mut forged: serde_json::Value = serde_json::from_str(&good.as_json()).expect("json");
    forged["content"] = "edited after signing".into();
    cases.push((conversion_raw(&a, &empty, &forged.to_string()), ""));
    let wrong_kind = EventBuilder::new(Kind::Custom(1), text)
        .tags([h.clone(), named.clone()].map(|tag| Tag::parse(tag).expect("tag")))
        .sign_with_keys(&a)
        .expect("sign");
    cases.push((carry(&wrong_kind), "kind:9"));
    cases.push((carry(&notice(&b, dm, name)), "converter must sign"));
    let mention = vec!["p".to_string(), hex(&b)];
    cases.push((
        carry(&notice_with(&a, text, &[h.clone(), named.clone(), mention])),
        "takes only its h tag",
    ));
    let attachment = vec![
        "imeta".to_string(),
        "url https://example.com/a.png".to_string(),
    ];
    cases.push((
        carry(&notice_with(
            &a,
            text,
            &[h.clone(), named.clone(), attachment],
        )),
        "takes only its h tag",
    ));
    cases.push((
        carry(&notice_with(&a, text, std::slice::from_ref(&h))),
        "one conversion tag",
    ));
    cases.push((
        carry(&notice(&a, Uuid::new_v4(), name)),
        "takes only its h tag",
    ));
    cases.push((carry(&notice(&a, dm, "Other")), "takes only its h tag"));
    cases.push((
        carry(&notice_with(&a, "  ", &[h.clone(), named.clone()])),
        "cannot be empty",
    ));
    cases.push((
        carry(&notice_with(
            &a,
            &"x".repeat(2049),
            &[h.clone(), named.clone()],
        )),
        "longer than 2048 bytes",
    ));
    cases.push((
        carry(&notice_with(
            &a,
            &format!("{text} nostr:npub1xyz"),
            &[h.clone(), named.clone()],
        )),
        "cannot reference",
    ));
    let stale = EventBuilder::new(Kind::Custom(9), text)
        .tags([h.clone(), named.clone()].map(|tag| Tag::parse(tag).expect("tag")))
        .custom_created_at(Timestamp::from(Timestamp::now().as_secs() - 2_000))
        .sign_with_keys(&a)
        .expect("sign");
    cases.push((carry(&stale), "too far from now"));

    for (conversion, needle) in cases {
        refused(send(&state, &tenant, &a, conversion).await, needle);
        assert_eq!(channel_type(&state, &tenant, dm).await, "dm");
    }

    // A notice already in the DM cannot carry a conversion. Its own text
    // keeps it apart from `good`, which would otherwise be the same event.
    let posted = notice_with(&a, "Posted first", &[h.clone(), named.clone()]);
    let result = send(&state, &tenant, &a, posted.clone())
        .await
        .expect("post");
    assert!(result.accepted, "{:?}", result.message);
    refused(
        send(&state, &tenant, &a, carry(&posted)).await,
        "already stored",
    );
    assert_eq!(channel_type(&state, &tenant, dm).await, "dm");

    // The DM still converts with a good notice.
    let result = send(&state, &tenant, &a, carry(&good))
        .await
        .expect("convert");
    assert!(result.accepted, "{:?}", result.message);
    assert_eq!(channel_type(&state, &tenant, dm).await, "stream");
}

/// A name of 255 emoji, four bytes each, converts: the notice's 2,048-byte
/// cap is on its sentence, not on the name it carries in a tag.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_long_emoji_name_converts() {
    let state = state().await;
    let tenant = community(&state, "dm-convert-emoji").await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let dm = open_dm(&state, &tenant, &a, &[&b, &c]).await;
    let name = "🦄".repeat(255);
    let result = send(&state, &tenant, &a, convert(&a, dm, &name))
        .await
        .expect("convert");
    assert!(result.accepted, "{:?}", result.message);
    assert_eq!(channel_type(&state, &tenant, dm).await, "stream");
}
