//! `buzz groups`: groups are named lists of people, kept as channels of type
//! `group` (NOSTR.md, "Groups"). A group is always open, its members are
//! people, never agents, and it keeps `admin_adds` on unless told otherwise;
//! the relay enforces all three. Ordinary channel reads leave groups out, so these
//! commands ask for them with `#t:["group"]` or by ID.
//!
//! Every command checks that the relay advertises `buzz-groups`, after its
//! own flags are checked, so an older relay is reported as such instead of
//! looking like a community with no groups.

use uuid::Uuid;

use crate::client::{extract_d_tag, extract_p_tags, print_create_response, BuzzClient};
use crate::commands::channels::{
    add_channel_members, cmd_remove_channel_member, cmd_update_channel, read_member_pubkeys,
    relay_supports, ChannelSummary,
};
use crate::error::CliError;
use crate::validate::{parse_uuid, validate_hex64};
use crate::OutputFormat;

/// The NIP-11 extension a relay advertises when it supports groups.
const GROUPS_EXTENSION: &str = "buzz-groups";

/// The channel type of a group.
const GROUP_TYPE: &str = "group";

/// Most kind:39002 memberships `groups list --member` reads.
const MAX_LISTED_MEMBERSHIPS: u32 = 10_000;

/// A group as `groups list` and `get` print it. Channel settings that this
/// command does not manage (type, visibility, `admin_adds`, `ttl`) are left out.
#[derive(Debug, serde::Serialize)]
pub(crate) struct GroupSummary {
    group_id: String,
    name: Option<String>,
    description: Option<String>,
    /// Labels: the `t` tags after the type.
    labels: Vec<String>,
    archived: bool,
    created_at: Option<u64>,
    updated_at: Option<u64>,
}

impl From<ChannelSummary> for GroupSummary {
    fn from(channel: ChannelSummary) -> Self {
        Self {
            group_id: channel.channel_id,
            name: channel.name,
            description: channel.description,
            labels: channel.labels,
            archived: channel.archived,
            created_at: channel.created_at,
            updated_at: channel.updated_at,
        }
    }
}

/// One group with its members (`{"pubkey", "role"}` each), as `groups get`
/// prints it.
#[derive(Debug, serde::Serialize)]
pub(crate) struct GroupWithMembers {
    #[serde(flatten)]
    group: GroupSummary,
    members: Vec<serde_json::Value>,
}

/// Whether `summary` (from a kind:39000) describes a group. The first `t`
/// tag is the channel type; a `group` label on another channel does not
/// count.
fn is_group(summary: &ChannelSummary) -> bool {
    summary.channel_type.as_deref() == Some(GROUP_TYPE)
}

async fn require_groups_support(client: &BuzzClient) -> Result<(), CliError> {
    if relay_supports(client, GROUPS_EXTENSION).await? {
        Ok(())
    } else {
        Err(CliError::Other(format!(
            "this relay does not support groups (missing \"{GROUPS_EXTENSION}\" in supported_extensions)"
        )))
    }
}

/// The first event `filter` returns, if any.
async fn query_one(
    client: &BuzzClient,
    filter: serde_json::Value,
) -> Result<Option<serde_json::Value>, CliError> {
    let raw = client.query(&filter).await?;
    let events: Vec<serde_json::Value> = serde_json::from_str(&raw)
        .map_err(|e| CliError::Other(format!("failed to parse query response: {e}")))?;
    Ok(events.into_iter().next())
}

/// The kind:39000 of the group with this ID, or `None` when no group has it
/// (no channel, or a channel of another type). `strong` reads from the
/// writer, so a check that gates a write sees a group created just before.
async fn group_metadata(
    client: &BuzzClient,
    group_id: Uuid,
    strong: bool,
) -> Result<Option<serde_json::Value>, CliError> {
    let mut filter = serde_json::json!({
        "kinds": [39000],
        "#d": [group_id.to_string()],
        "limit": 1,
    });
    if strong {
        filter["consistency"] = serde_json::json!("strong");
    }
    Ok(query_one(client, filter)
        .await?
        .filter(|event| is_group(&ChannelSummary::from_event(event))))
}

/// Refuses a change to `group_id` unless it is a group, so the group
/// commands never edit an ordinary channel.
async fn require_group(client: &BuzzClient, group_id: Uuid) -> Result<(), CliError> {
    match group_metadata(client, group_id, true).await? {
        Some(_) => Ok(()),
        None => Err(CliError::NotFound(format!("no group has ID {group_id}"))),
    }
}

/// Create a group; the caller becomes its owner, and `members` join it. With
/// `admin_adds` off, people join and add others under the channel rules.
pub async fn cmd_create_group(
    client: &BuzzClient,
    name: &str,
    description: Option<&str>,
    members: &[String],
    admin_adds: bool,
) -> Result<(), CliError> {
    let group_id = Uuid::new_v4();
    let members: Vec<&str> = members.iter().map(String::as_str).collect();
    let builder = buzz_sdk::build_create_group(
        group_id,
        name,
        description,
        &client.public_key().to_hex(),
        &members,
        admin_adds,
    )
    .map_err(|e| CliError::Usage(format!("{e}")))?;
    require_groups_support(client).await?;
    let event = client.sign_event(builder).await?;
    let resp = client.submit_event(event).await?;
    print_create_response(&resp, "group_id", &group_id.to_string());
    Ok(())
}

/// Groups in the community, or with `member` only the ones the caller
/// belongs to. Archived groups only with `include_archived`.
pub(crate) async fn list_groups(
    client: &BuzzClient,
    member: bool,
    include_archived: bool,
    limit: u32,
) -> Result<Vec<GroupSummary>, CliError> {
    require_groups_support(client).await?;
    let keep =
        |summary: &ChannelSummary| is_group(summary) && (include_archived || !summary.archived);
    let events = if member {
        let memberships = client
            .query_paginated(
                serde_json::json!({
                    "kinds": [39002],
                    "#p": [client.public_key().to_hex()],
                    "#t": [GROUP_TYPE],
                }),
                MAX_LISTED_MEMBERSHIPS,
            )
            .await?;
        let ids: Vec<String> = memberships
            .iter()
            .map(extract_d_tag)
            .filter(|id| !id.is_empty())
            .collect();
        let mut kept = Vec::new();
        for chunk in ids.chunks(crate::client::QUERY_PAGE_SIZE as usize) {
            let page = client
                .query_paginated(
                    serde_json::json!({"kinds": [39000], "#d": chunk}),
                    chunk.len() as u32,
                )
                .await?;
            kept.extend(
                page.into_iter()
                    .filter(|event| keep(&ChannelSummary::from_event(event))),
            );
            if kept.len() >= limit as usize {
                break;
            }
        }
        kept.truncate(limit as usize);
        kept
    } else {
        client
            .query_paginated_keeping(
                serde_json::json!({"kinds": [39000], "#t": [GROUP_TYPE]}),
                limit,
                |event| keep(&ChannelSummary::from_event(event)),
            )
            .await?
    };
    Ok(events
        .iter()
        .map(|event| ChannelSummary::from_event(event).into())
        .collect())
}

/// List groups; see [`list_groups`]. `compact` prints only `group_id` and
/// `name`.
pub async fn cmd_list_groups(
    client: &BuzzClient,
    member: bool,
    include_archived: bool,
    limit: u32,
    format: &OutputFormat,
) -> Result<(), CliError> {
    let groups = list_groups(client, member, include_archived, limit).await?;
    let output = match format {
        OutputFormat::Compact => serde_json::Value::Array(
            groups
                .iter()
                .map(|g| serde_json::json!({"group_id": g.group_id, "name": g.name}))
                .collect(),
        ),
        OutputFormat::Json | OutputFormat::Agent => serde_json::to_value(&groups)
            .map_err(|e| CliError::Other(format!("serializing groups: {e}")))?,
    };
    println!("{output}");
    Ok(())
}

/// One group with its members and their roles, or `None` when no group has
/// this ID.
pub(crate) async fn get_group(
    client: &BuzzClient,
    group_id: &str,
) -> Result<Option<GroupWithMembers>, CliError> {
    let group_id = parse_uuid(group_id)?;
    require_groups_support(client).await?;
    let Some(event) = group_metadata(client, group_id, false).await? else {
        return Ok(None);
    };
    let members = query_one(
        client,
        serde_json::json!({"kinds": [39002], "#d": [group_id.to_string()], "limit": 1}),
    )
    .await?;
    Ok(Some(GroupWithMembers {
        group: ChannelSummary::from_event(&event).into(),
        members: members.as_ref().map(extract_p_tags).unwrap_or_default(),
    }))
}

/// Print one group (see [`get_group`]), or `null` when no group has this
/// ID. `compact` prints only `group_id`, `name` and `members`.
pub async fn cmd_get_group(
    client: &BuzzClient,
    group_id: &str,
    format: &OutputFormat,
) -> Result<(), CliError> {
    let output = match get_group(client, group_id).await? {
        None => serde_json::Value::Null,
        Some(group) => match format {
            OutputFormat::Compact => serde_json::json!({
                "group_id": group.group.group_id,
                "name": group.group.name,
                "members": group.members,
            }),
            OutputFormat::Json | OutputFormat::Agent => serde_json::to_value(&group)
                .map_err(|e| CliError::Other(format!("serializing group: {e}")))?,
        },
    };
    println!("{output}");
    Ok(())
}

/// Rename a group or change its description. Owners and admins only.
pub async fn cmd_update_group(
    client: &BuzzClient,
    group_id: &str,
    name: Option<&str>,
    description: Option<&str>,
) -> Result<(), CliError> {
    if name.is_none() && description.is_none() {
        return Err(CliError::Usage(
            "give --name or --description to change".into(),
        ));
    }
    if let Some(error) = name.and_then(buzz_core::channel::channel_name_error) {
        return Err(CliError::Usage(error.replacen("channel", "group", 1)));
    }
    let group_id = parse_uuid(group_id)?;
    require_groups_support(client).await?;
    require_group(client, group_id).await?;
    cmd_update_channel(
        client,
        &group_id.to_string(),
        name,
        description,
        None,
        None,
        false,
        None,
        None,
        None,
        None,
    )
    .await
}

/// Add people to a group, or change the role of people already in it, with
/// `role`. Owners and admins only while `admin_adds` is on (the default);
/// the relay refuses agents.
pub async fn cmd_add_group_members(
    client: &BuzzClient,
    group_id: &str,
    pubkeys: &[String],
    pubkeys_file: Option<&str>,
    role: Option<crate::GroupRoleArg>,
) -> Result<(), CliError> {
    let group_id = parse_uuid(group_id)?;
    let (pubkeys, single_add) = read_member_pubkeys(pubkeys, pubkeys_file)?;
    require_groups_support(client).await?;
    require_group(client, group_id).await?;
    add_channel_members(
        client,
        &group_id.to_string(),
        &pubkeys,
        single_add,
        role.map(|role| role.as_str()),
    )
    .await
}

/// Remove a person from a group. Owners and admins only.
pub async fn cmd_remove_group_member(
    client: &BuzzClient,
    group_id: &str,
    pubkey: &str,
) -> Result<(), CliError> {
    let group_id = parse_uuid(group_id)?;
    validate_hex64(pubkey)?;
    require_groups_support(client).await?;
    require_group(client, group_id).await?;
    cmd_remove_channel_member(client, &group_id.to_string(), pubkey).await
}

pub async fn dispatch(
    cmd: crate::GroupsCmd,
    client: &BuzzClient,
    format: &OutputFormat,
) -> Result<(), CliError> {
    use crate::GroupsCmd;
    match cmd {
        GroupsCmd::Create {
            name,
            description,
            member,
            admin_adds,
        } => cmd_create_group(client, &name, description.as_deref(), &member, admin_adds).await,
        GroupsCmd::List {
            member,
            include_archived,
            limit,
        } => cmd_list_groups(client, member, include_archived, limit, format).await,
        GroupsCmd::Get { group } => cmd_get_group(client, &group, format).await,
        GroupsCmd::Update {
            group,
            name,
            description,
        } => cmd_update_group(client, &group, name.as_deref(), description.as_deref()).await,
        GroupsCmd::Add {
            group,
            pubkey,
            pubkeys_file,
            role,
        } => cmd_add_group_members(client, &group, &pubkey, pubkeys_file.as_deref(), role).await,
        GroupsCmd::Remove { group, pubkey } => {
            cmd_remove_group_member(client, &group, &pubkey).await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Bytes;
    use axum::extract::State;
    use axum::routing::{get, post};
    use axum::Router;
    use nostr::Keys;
    use serde_json::{json, Value};
    use tokio::net::TcpListener;

    use super::*;

    const GROUP: &str = "6f1c9a52-4b6e-4c1d-9d0e-2a7b8c3d4e5f";
    const ARCHIVED: &str = "7a2d0b63-5c7f-4d2e-8e1f-3b8c9d4e5f60";
    const STREAM: &str = "8b3e1c74-6d80-4e3f-9f20-4c9d0e5f6071";
    const LABELED: &str = "9c4f2d85-7e91-4f40-a031-5d0e1f607182";

    fn metadata(id: &str, tags: &[&[&str]]) -> Value {
        let mut all = vec![json!(["d", id]), json!(["name", format!("n-{id}")])];
        all.extend(tags.iter().map(|tag| json!(tag)));
        json!({"id": "0".repeat(64), "kind": 39000, "created_at": 1, "tags": all})
    }

    /// A group, an archived group, a stream, and a stream labeled `group`.
    /// The labeled stream matches `#t:["group"]`, as on a real relay.
    fn channels() -> Vec<Value> {
        vec![
            metadata(GROUP, &[&["t", "group"], &["public"], &["admin_adds"]]),
            metadata(ARCHIVED, &[&["t", "group"], &["archived", "true"]]),
            metadata(STREAM, &[&["t", "stream"], &["public"]]),
            metadata(LABELED, &[&["t", "stream"], &["t", "group"]]),
        ]
    }

    fn tag_values(event: &Value, key: &str) -> Vec<String> {
        event["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tag| tag[0] == key)
            .filter_map(|tag| tag[1].as_str().map(str::to_string))
            .collect()
    }

    fn strings(filter: &Value, key: &str) -> Vec<String> {
        filter[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    }

    /// What the relay below answers a filter with: the channels whose `d`
    /// or `t` matches, and for kind:39002 one membership in every channel.
    fn answer(filter: &Value, member: &str) -> Vec<Value> {
        let kind = filter["kinds"][0].as_u64();
        let (ids, types) = (strings(filter, "#d"), strings(filter, "#t"));
        let matches = |event: &Value| {
            (ids.is_empty() || ids.contains(&tag_values(event, "d")[0]))
                && (types.is_empty() || tag_values(event, "t").iter().any(|t| types.contains(t)))
        };
        let events = channels().into_iter().filter(matches);
        match kind {
            Some(39000) => events.collect(),
            Some(39002) => events
                .map(|channel| {
                    let mut tags = vec![json!(["d", tag_values(&channel, "d")[0]])];
                    tags.push(json!(["p", member, "", "admin"]));
                    tags.extend(tag_values(&channel, "t").iter().map(|t| json!(["t", t])));
                    json!({"id": "1".repeat(64), "kind": 39002, "created_at": 1, "tags": tags})
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    #[derive(Clone)]
    struct Relay {
        extensions: Arc<Vec<&'static str>>,
        member: Arc<String>,
        filters: Arc<Mutex<Vec<Value>>>,
        submitted: Arc<Mutex<Vec<Value>>>,
    }

    /// A relay that advertises `extensions`, answers `/query` with
    /// [`answer`], and records every filter and every event posted.
    async fn relay(extensions: Vec<&'static str>) -> (BuzzClient, Relay) {
        let keys = Keys::generate();
        let state = Relay {
            extensions: Arc::new(extensions),
            member: Arc::new(keys.public_key().to_hex()),
            filters: Arc::default(),
            submitted: Arc::default(),
        };
        let app = Router::new()
            .route(
                "/info",
                get(|State(s): State<Relay>| async move {
                    json!({"supported_extensions": *s.extensions}).to_string()
                }),
            )
            .route(
                "/query",
                post(|State(s): State<Relay>, body: Bytes| async move {
                    let filters: Vec<Value> = serde_json::from_slice(&body).unwrap_or_default();
                    let events: Vec<Value> = filters
                        .iter()
                        .flat_map(|filter| answer(filter, &s.member))
                        .collect();
                    s.filters.lock().unwrap().extend(filters);
                    Value::Array(events).to_string()
                }),
            )
            .route(
                "/events",
                post(|State(s): State<Relay>, body: Bytes| async move {
                    s.submitted
                        .lock()
                        .unwrap()
                        .push(serde_json::from_slice(&body).expect("event json"));
                    r#"{"event_id":"deadbeef","accepted":true,"message":""}"#.to_string()
                }),
            )
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BuzzClient::new(
            format!("http://{addr}"),
            crate::credentials::Credentials::from_keys(keys),
        )
        .unwrap();
        (client, state)
    }

    fn ids(groups: &[GroupSummary]) -> Vec<&str> {
        groups.iter().map(|g| g.group_id.as_str()).collect()
    }

    /// The first `t` tag is the type: a channel labeled `group` is not a
    /// group.
    #[test]
    fn only_the_group_type_is_a_group() {
        let group = json!({"tags": [["d", "x"], ["t", "group"]]});
        let labeled = json!({"tags": [["d", "x"], ["t", "stream"], ["t", "group"]]});
        assert!(is_group(&ChannelSummary::from_event(&group)));
        assert!(!is_group(&ChannelSummary::from_event(&labeled)));
    }

    /// Mutation: drop the `require_group` call, or its type check → RED.
    #[tokio::test]
    async fn edits_refuse_a_channel_that_is_not_a_group() {
        let (client, relay) = relay(vec![GROUPS_EXTENSION]).await;
        let person = "a".repeat(64);
        for id in [STREAM, LABELED] {
            let error =
                cmd_add_group_members(&client, id, std::slice::from_ref(&person), None, None)
                    .await
                    .unwrap_err();
            assert!(matches!(error, CliError::NotFound(_)), "{id}: {error:?}");
            let error = cmd_remove_group_member(&client, id, &person)
                .await
                .unwrap_err();
            assert!(matches!(error, CliError::NotFound(_)), "{id}: {error:?}");
            let error = cmd_update_group(&client, id, Some("renamed"), None)
                .await
                .unwrap_err();
            assert!(matches!(error, CliError::NotFound(_)), "{id}: {error:?}");
        }
        assert!(relay.submitted.lock().unwrap().is_empty());

        // An uppercase ID is the same group: the lookup uses the `d` form.
        cmd_add_group_members(
            &client,
            &GROUP.to_ascii_uppercase(),
            std::slice::from_ref(&person),
            None,
            Some(crate::GroupRoleArg::Owner),
        )
        .await
        .unwrap();
        let submitted = relay.submitted.lock().unwrap().clone();
        assert_eq!(submitted.len(), 1);
        assert_eq!(submitted[0]["kind"], 9000);
        assert_eq!(tag_values(&submitted[0], "h"), vec![GROUP]);
        assert_eq!(tag_values(&submitted[0], "p"), vec![person]);
        assert_eq!(tag_values(&submitted[0], "role"), vec!["owner"]);
    }

    /// A bad name or pubkeys file is a usage error before any relay call.
    /// Mutation: move the `update` name check or the `add` file read after
    /// `require_group` → RED.
    #[tokio::test]
    async fn bad_input_fails_before_any_relay_call() {
        let (client, relay) = relay(vec![GROUPS_EXTENSION]).await;
        for name in ["", "###"] {
            let error = cmd_update_group(&client, GROUP, Some(name), None)
                .await
                .unwrap_err();
            let CliError::Usage(message) = error else {
                panic!("{name:?}: {error:?}");
            };
            assert_eq!(message, "group name is required");
        }
        let missing = std::env::temp_dir().join(format!("buzz-no-such-file-{}", Uuid::new_v4()));
        let error = cmd_add_group_members(&client, GROUP, &[], missing.to_str(), None)
            .await
            .unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        assert!(relay.filters.lock().unwrap().is_empty());
        assert!(relay.submitted.lock().unwrap().is_empty());
    }

    /// The lookup that gates a write reads from the writer, and names the
    /// group in its `d` form. Mutation: drop `consistency` or the
    /// `parse_uuid` normalization → RED.
    #[tokio::test]
    async fn the_group_check_before_a_write_is_strong() {
        let (client, relay) = relay(vec![GROUPS_EXTENSION]).await;
        cmd_update_group(&client, &GROUP.to_ascii_uppercase(), Some("renamed"), None)
            .await
            .unwrap();
        let filters = relay.filters.lock().unwrap().clone();
        let check = filters
            .iter()
            .find(|f| f["kinds"][0] == 39000)
            .expect("group check");
        assert_eq!(check["consistency"], "strong", "{check}");
        assert_eq!(strings(check, "#d"), vec![GROUP]);
        assert_eq!(relay.submitted.lock().unwrap().len(), 1);
    }

    /// Every command reports a relay without groups, rather than showing no
    /// groups. Mutation: drop any command's `require_groups_support` → RED.
    #[tokio::test]
    async fn every_command_refuses_a_relay_without_groups() {
        let (client, relay) = relay(vec!["buzz-admin-adds"]).await;
        let person = "a".repeat(64);
        let unsupported = |result: Result<(), CliError>| {
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains("does not support groups"),
                "{error:?}"
            );
        };
        unsupported(cmd_create_group(&client, "reviewers", None, &[], true).await);
        unsupported(list_groups(&client, false, false, 10).await.map(drop));
        unsupported(list_groups(&client, true, false, 10).await.map(drop));
        unsupported(get_group(&client, GROUP).await.map(drop));
        unsupported(cmd_update_group(&client, GROUP, Some("x"), None).await);
        unsupported(
            cmd_add_group_members(&client, GROUP, std::slice::from_ref(&person), None, None).await,
        );
        unsupported(cmd_remove_group_member(&client, GROUP, &person).await);
        assert!(relay.filters.lock().unwrap().is_empty());
        assert!(relay.submitted.lock().unwrap().is_empty());

        // Bad flags still fail first, without a network call.
        let error = get_group(&client, "not-a-uuid").await.unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        let error = cmd_add_group_members(&client, GROUP, &["nope".into()], None, None)
            .await
            .unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    }

    /// `list` and `list --member` ask for groups by type and keep only
    /// groups, without archived ones unless asked.
    #[tokio::test]
    async fn list_keeps_only_groups() {
        let (client, relay) = relay(vec![GROUPS_EXTENSION]).await;
        let groups = list_groups(&client, false, false, 10).await.unwrap();
        assert_eq!(ids(&groups), vec![GROUP]);
        let groups = list_groups(&client, false, true, 10).await.unwrap();
        assert_eq!(ids(&groups), vec![GROUP, ARCHIVED]);
        let filters = relay.filters.lock().unwrap().clone();
        assert!(filters
            .iter()
            .all(|f| f["kinds"] == json!([39000]) && strings(f, "#t") == vec![GROUP_TYPE]));

        relay.filters.lock().unwrap().clear();
        let groups = list_groups(&client, true, false, 10).await.unwrap();
        assert_eq!(ids(&groups), vec![GROUP]);
        let filters = relay.filters.lock().unwrap().clone();
        assert_eq!(filters[0]["kinds"], json!([39002]));
        assert_eq!(strings(&filters[0], "#p"), vec![relay.member.as_str()]);
        assert_eq!(strings(&filters[0], "#t"), vec![GROUP_TYPE]);
        assert_eq!(filters[1]["kinds"], json!([39000]));
        let output = serde_json::to_value(&groups).unwrap();
        assert_eq!(output[0]["group_id"], GROUP);
        assert!(output[0].get("channel_id").is_none(), "{output}");
    }

    /// `get` is `None` for a channel that is not a group, and carries the
    /// members for a group.
    #[tokio::test]
    async fn get_finds_only_groups_with_their_members() {
        let (client, relay) = relay(vec![GROUPS_EXTENSION]).await;
        assert!(get_group(&client, STREAM).await.unwrap().is_none());
        assert!(get_group(&client, LABELED).await.unwrap().is_none());
        let group = get_group(&client, GROUP).await.unwrap().expect("group");
        let output = serde_json::to_value(&group).unwrap();
        assert_eq!(output["group_id"], GROUP);
        assert_eq!(
            output["members"],
            json!([{"pubkey": relay.member.as_str(), "role": "admin"}])
        );
    }
}
