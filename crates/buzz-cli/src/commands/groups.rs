//! `buzz groups`: groups are named lists of people, kept as channels of type
//! `group` (NOSTR.md, "Groups"). A group is always open, its members are
//! people, never agents, and it keeps `admin_adds` on unless told otherwise;
//! the relay enforces all three. Ordinary channel reads leave groups out, so these
//! commands ask for them with `#t:["group"]` or by ID.
//!
//! Every command checks that the relay advertises `buzz-groups`, after its
//! own flags are checked, so an older relay is reported as such instead of
//! looking like a community with no groups.
//!
//! A group's `handle` and `mentionable` settings, and mentioning a group
//! with `messages send --mention-group`, need the relay to advertise
//! `buzz-mentionable-groups` too: a relay without it would ignore them.

use uuid::Uuid;

use crate::client::normalize_write_response;
use crate::client::{extract_d_tag, extract_p_tags, print_create_response, BuzzClient};
use crate::commands::channels::{
    add_channel_members, cmd_remove_channel_member, read_member_pubkeys, relay_extensions,
    relay_supports, ChannelSummary,
};
use crate::error::CliError;
use crate::validate::{parse_uuid, validate_hex64};
use crate::OutputFormat;

/// The NIP-11 extension a relay advertises when it supports groups.
const GROUPS_EXTENSION: &str = "buzz-groups";

/// The NIP-11 extension a relay advertises when it honors group handles,
/// the `mentionable` setting and `g` mention tags.
pub(crate) const MENTIONABLE_GROUPS_EXTENSION: &str = "buzz-mentionable-groups";

/// The channel type of a group.
const GROUP_TYPE: &str = "group";

/// Most kind:39002 memberships `groups list --member` reads.
const MAX_LISTED_MEMBERSHIPS: u32 = 10_000;

/// The label a relay with [`MENTIONABLE_GROUPS_EXTENSION`] puts on every
/// mentionable group's kind:39000, beside the bare `["mentionable"]` flag.
const MENTIONABLE_LABEL: &str = "mentionable";

/// Most mentionable groups `messages send --mention-group` reads to resolve
/// handles.
/// More is an error rather than a handle wrongly reported missing.
const MAX_RESOLVED_GROUPS: u32 = 10_000;

/// A group as `groups list` and `get` print it. Channel settings that this
/// command does not manage (type, visibility, `admin_adds`, `ttl`) are left out.
#[derive(Debug, serde::Serialize)]
pub(crate) struct GroupSummary {
    group_id: String,
    name: Option<String>,
    description: Option<String>,
    /// Labels: the `t` tags after the type.
    labels: Vec<String>,
    /// What people write after `@` to mention the group, from `["handle", ...]`.
    handle: Option<String>,
    /// Whether people can mention the group, from the bare `["mentionable"]`
    /// flag.
    mentionable: bool,
    archived: bool,
    created_at: Option<u64>,
    updated_at: Option<u64>,
}

impl GroupSummary {
    /// The group a kind:39000 describes.
    fn from_event(event: &serde_json::Value) -> Self {
        let channel = ChannelSummary::from_event(event);
        let (mut handle, mut mentionable) = (None, false);
        let tags = event.get("tags").and_then(|t| t.as_array());
        for tag in tags.into_iter().flatten().filter_map(|t| t.as_array()) {
            match tag.first().and_then(|v| v.as_str()) {
                Some("handle") if handle.is_none() => {
                    handle = tag.get(1).and_then(|v| v.as_str()).map(str::to_string);
                }
                Some("mentionable") => mentionable = true,
                _ => {}
            }
        }
        Self {
            group_id: channel.channel_id,
            name: channel.name,
            description: channel.description,
            labels: channel.labels,
            handle,
            mentionable,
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
        Err(no_groups_support())
    }
}

fn no_groups_support() -> CliError {
    CliError::Other(format!(
        "this relay does not support groups (missing \"{GROUPS_EXTENSION}\" in supported_extensions)"
    ))
}

/// The refusal for `what` on a relay without [`MENTIONABLE_GROUPS_EXTENSION`].
fn no_mentionable_groups_support(what: &str) -> CliError {
    CliError::Other(format!(
        "this relay does not support mentionable groups (missing \"{MENTIONABLE_GROUPS_EXTENSION}\" in supported_extensions); it would ignore {what}"
    ))
}

/// Refuse a handle or `mentionable` setting, or a group mention, on a relay
/// that does not advertise [`MENTIONABLE_GROUPS_EXTENSION`]. Call it before
/// anything is written.
pub(crate) async fn require_mentionable_groups_support(
    client: &BuzzClient,
    what: &str,
) -> Result<(), CliError> {
    if relay_supports(client, MENTIONABLE_GROUPS_EXTENSION).await? {
        Ok(())
    } else {
        Err(no_mentionable_groups_support(what))
    }
}

/// Refuse unless the relay advertises groups and, when `flags` names
/// mentionable settings, [`MENTIONABLE_GROUPS_EXTENSION`] too, from one
/// NIP-11 read.
async fn require_group_settings_support(
    client: &BuzzClient,
    flags: Option<&str>,
) -> Result<(), CliError> {
    let Some(flags) = flags else {
        return require_groups_support(client).await;
    };
    let extensions = relay_extensions(client).await?;
    if !extensions.iter().any(|e| e == GROUPS_EXTENSION) {
        return Err(no_groups_support());
    }
    if !extensions.iter().any(|e| e == MENTIONABLE_GROUPS_EXTENSION) {
        return Err(no_mentionable_groups_support(flags));
    }
    Ok(())
}

/// `handle` as the relay stores it: without a leading `@`, in lowercase.
/// A usage error when it is not a valid handle.
pub(crate) fn normalize_handle(handle: &str) -> Result<String, CliError> {
    let handle = handle
        .strip_prefix('@')
        .unwrap_or(handle)
        .to_ascii_lowercase();
    match buzz_sdk::group_handle_error(&handle) {
        Some(error) => Err(CliError::Usage(error)),
        None => Ok(handle),
    }
}

/// The settings flags that need [`MENTIONABLE_GROUPS_EXTENSION`], for its
/// refusal: a handle, or `mentionable` either way. A relay without the
/// extension does not apply `["mentionable", "false"]` either: it ignores
/// the tag beside other edits, and refuses a kind:9002 with nothing else.
fn mentionable_flags(handle: Option<&str>, mentionable: Option<bool>) -> Option<&'static str> {
    match (handle.is_some(), mentionable.is_some()) {
        (true, true) => Some("--handle and --mentionable"),
        (true, false) => Some("--handle"),
        (false, true) => Some("--mentionable"),
        (false, false) => None,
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
/// `handle` and `mentionable` set how people mention it; without a handle
/// the relay uses the group's name.
pub async fn cmd_create_group(
    client: &BuzzClient,
    name: &str,
    description: Option<&str>,
    members: &[String],
    admin_adds: bool,
    handle: Option<&str>,
    mentionable: bool,
) -> Result<(), CliError> {
    let group_id = Uuid::new_v4();
    let members: Vec<&str> = members.iter().map(String::as_str).collect();
    let handle = handle.map(normalize_handle).transpose()?;
    let settings = buzz_sdk::group_settings_tags(handle.as_deref(), mentionable.then_some(true))
        .map_err(|e| CliError::Usage(format!("{e}")))?;
    let builder = buzz_sdk::build_create_group(
        group_id,
        name,
        description,
        &client.public_key().to_hex(),
        &members,
        admin_adds,
    )
    .map_err(|e| CliError::Usage(format!("{e}")))?
    .tags(settings);
    require_group_settings_support(
        client,
        mentionable_flags(handle.as_deref(), mentionable.then_some(true)),
    )
    .await?;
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
    Ok(events.iter().map(GroupSummary::from_event).collect())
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
        group: GroupSummary::from_event(&event),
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

/// Rename a group, change its description or handle, or turn mentioning it
/// on or off. Owners and admins only.
pub async fn cmd_update_group(
    client: &BuzzClient,
    group_id: &str,
    name: Option<&str>,
    description: Option<&str>,
    handle: Option<&str>,
    mentionable: Option<bool>,
) -> Result<(), CliError> {
    if name.is_none() && description.is_none() && handle.is_none() && mentionable.is_none() {
        return Err(CliError::Usage(
            "give --name, --description, --handle or --mentionable to change".into(),
        ));
    }
    if let Some(error) = name.and_then(buzz_core::channel::channel_name_error) {
        return Err(CliError::Usage(error.replacen("channel", "group", 1)));
    }
    let handle = handle.map(normalize_handle).transpose()?;
    let group_id = parse_uuid(group_id)?;
    let builder =
        buzz_sdk::build_update_group(group_id, name, description, handle.as_deref(), mentionable)
            .map_err(|e| CliError::Usage(format!("{e}")))?;
    require_group_settings_support(client, mentionable_flags(handle.as_deref(), mentionable))
        .await?;
    require_group(client, group_id).await?;
    let event = client.sign_event(builder).await?;
    let resp = client.submit_event(event).await?;
    println!("{}", normalize_write_response(&resp));
    Ok(())
}

/// The group ID behind each of `handles`, in order, for a message that
/// mentions them, among unarchived mentionable groups. Refuses a handle no
/// such group has, or more than one has, and a relay without
/// [`MENTIONABLE_GROUPS_EXTENSION`].
pub(crate) async fn resolve_mention_groups(
    client: &BuzzClient,
    handles: &[String],
) -> Result<Vec<(String, Uuid)>, CliError> {
    resolve_mention_groups_capped(client, handles, MAX_RESOLVED_GROUPS).await
}

/// [`resolve_mention_groups`], reading at most `cap` labeled channels.
async fn resolve_mention_groups_capped(
    client: &BuzzClient,
    handles: &[String],
    cap: u32,
) -> Result<Vec<(String, Uuid)>, CliError> {
    let mut wanted: Vec<String> = Vec::new();
    for handle in handles {
        let handle = normalize_handle(handle)?;
        if !wanted.contains(&handle) {
            wanted.push(handle);
        }
    }
    require_mentionable_groups_support(client, "--mention-group").await?;
    // Only mentionable groups count: turning mentionable on stores a unique
    // handle, but a group nobody edited since handles arrived shows one
    // derived from its name, which may repeat another's. A relay that
    // advertises the extension labels every mentionable group
    // `["t", "mentionable"]`, so one read of that label serves every handle;
    // the type and flag are still checked. The read is from the writer: a
    // replica that has not seen a handle move to another group would mention
    // the group that gave it up.
    let events = client
        .query_paginated(
            serde_json::json!({
                "kinds": [39000],
                "#t": [MENTIONABLE_LABEL],
                "consistency": "strong",
            }),
            cap + 1,
        )
        .await?;
    if events.len() > cap as usize {
        return Err(CliError::Other(format!(
            "could not resolve group handles: more than {cap} channels carry the mentionable label"
        )));
    }
    let groups: Vec<GroupSummary> = events
        .iter()
        .filter(|event| is_group(&ChannelSummary::from_event(event)))
        .map(GroupSummary::from_event)
        .filter(|group| !group.archived && group.mentionable)
        .collect();
    wanted
        .into_iter()
        .map(|handle| {
            let matching: Vec<&GroupSummary> = groups
                .iter()
                .filter(|g| g.handle.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(&handle)))
                .collect();
            let group = match matching.as_slice() {
                [group] => group,
                [] => {
                    return Err(CliError::NotFound(format!(
                        "no mentionable group has the handle @{handle}; its owners or admins can turn mentioning on with `buzz groups update --group <id> --mentionable true`"
                    )))
                }
                _ => {
                    return Err(CliError::Usage(format!(
                        "more than one mentionable group has the handle @{handle}"
                    )))
                }
            };
            Ok((handle, parse_uuid(&group.group_id)?))
        })
        .collect()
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
            handle,
            mentionable,
        } => {
            cmd_create_group(
                client,
                &name,
                description.as_deref(),
                &member,
                admin_adds,
                handle.as_deref(),
                mentionable,
            )
            .await
        }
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
            handle,
            mentionable,
        } => {
            cmd_update_group(
                client,
                &group,
                name.as_deref(),
                description.as_deref(),
                handle.as_deref(),
                mentionable,
            )
            .await
        }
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
    const QUIET: &str = "ad503e96-8fa2-4051-b142-6e1f20718293";
    const CREATOR: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn metadata(id: &str, tags: &[&[&str]]) -> Value {
        let mut all = vec![json!(["d", id]), json!(["name", format!("n-{id}")])];
        all.extend(tags.iter().map(|tag| json!(tag)));
        json!({"id": "0".repeat(64), "kind": 39000, "created_at": 1, "tags": all})
    }

    /// A mentionable group, an archived group, a stream, a stream labeled
    /// `group`, and a group nobody can mention. The labeled stream matches
    /// `#t:["group"]`, as on a real relay.
    fn channels() -> Vec<Value> {
        vec![
            metadata(
                GROUP,
                &[
                    &["t", "group"],
                    &["public"],
                    &["admin_adds"],
                    // The relay writes the marker after `P`, as #10472 does.
                    &["P", CREATOR],
                    &["t", "mentionable"],
                    &["handle", "reviewers"],
                    &["mentionable"],
                ],
            ),
            metadata(
                ARCHIVED,
                &[
                    &["t", "group"],
                    // The relay writes the marker after `P`, as #10472 does.
                    &["P", CREATOR],
                    &["t", "mentionable"],
                    &["archived", "true"],
                    &["handle", "retired"],
                    &["mentionable"],
                ],
            ),
            metadata(
                STREAM,
                // A stream that claims the label and flag is still no group.
                &[
                    &["t", "stream"],
                    // The relay writes the marker after `P`, as #10472 does.
                    &["P", CREATOR],
                    &["t", "mentionable"],
                    &["public"],
                    &["handle", "stream"],
                    &["mentionable"],
                ],
            ),
            metadata(
                LABELED,
                &[&["t", "stream"], &["t", "group"], &["handle", "labeled"]],
            ),
            metadata(QUIET, &[&["t", "group"], &["handle", "quiet"]]),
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
        info_reads: Arc<Mutex<u32>>,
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
            info_reads: Arc::default(),
            member: Arc::new(keys.public_key().to_hex()),
            filters: Arc::default(),
            submitted: Arc::default(),
        };
        let app = Router::new()
            .route(
                "/info",
                get(|State(s): State<Relay>| async move {
                    *s.info_reads.lock().unwrap() += 1;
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
            let error = cmd_update_group(&client, id, Some("renamed"), None, None, None)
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
            let error = cmd_update_group(&client, GROUP, Some(name), None, None, None)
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
        cmd_update_group(
            &client,
            &GROUP.to_ascii_uppercase(),
            Some("renamed"),
            None,
            None,
            None,
        )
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
        unsupported(cmd_create_group(&client, "reviewers", None, &[], true, None, false).await);
        unsupported(list_groups(&client, false, false, 10).await.map(drop));
        unsupported(list_groups(&client, true, false, 10).await.map(drop));
        unsupported(get_group(&client, GROUP).await.map(drop));
        unsupported(cmd_update_group(&client, GROUP, Some("x"), None, None, None).await);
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
        assert_eq!(ids(&groups), vec![GROUP, QUIET]);
        let groups = list_groups(&client, false, true, 10).await.unwrap();
        assert_eq!(ids(&groups), vec![GROUP, ARCHIVED, QUIET]);
        let filters = relay.filters.lock().unwrap().clone();
        assert!(filters
            .iter()
            .all(|f| f["kinds"] == json!([39000]) && strings(f, "#t") == vec![GROUP_TYPE]));

        relay.filters.lock().unwrap().clear();
        let groups = list_groups(&client, true, false, 10).await.unwrap();
        assert_eq!(ids(&groups), vec![GROUP, QUIET]);
        let filters = relay.filters.lock().unwrap().clone();
        assert_eq!(filters[0]["kinds"], json!([39002]));
        assert_eq!(strings(&filters[0], "#p"), vec![relay.member.as_str()]);
        assert_eq!(strings(&filters[0], "#t"), vec![GROUP_TYPE]);
        assert_eq!(filters[1]["kinds"], json!([39000]));
        let output = serde_json::to_value(&groups).unwrap();
        assert_eq!(output[0]["group_id"], GROUP);
        assert_eq!(output[0]["handle"], "reviewers");
        assert_eq!(output[0]["mentionable"], true);
        // The relay's `["t", "mentionable"]` marker follows `P`, so it is no label.
        assert_eq!(output[0]["labels"], json!([]));
        assert_eq!(output[1]["handle"], "quiet");
        assert_eq!(output[1]["mentionable"], false);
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
        assert_eq!(output["handle"], "reviewers");
        assert_eq!(output["mentionable"], true);
        assert_eq!(
            output["members"],
            json!([{"pubkey": relay.member.as_str(), "role": "admin"}])
        );
    }

    /// A handle or `mentionable`, either way, needs the relay to honor them.
    /// Mutation: drop either `require_mentionable_groups_support` call, or
    /// exempt `false` → RED.
    #[tokio::test]
    async fn mentionable_settings_need_the_extension() {
        let (client, relay) = relay(vec![GROUPS_EXTENSION]).await;
        let refused = |result: Result<(), CliError>, flags: &str| {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains(MENTIONABLE_GROUPS_EXTENSION) && error.contains(flags),
                "{error}"
            );
        };
        refused(
            cmd_create_group(&client, "reviewers", None, &[], true, None, true).await,
            "ignore --mentionable",
        );
        refused(
            cmd_create_group(&client, "reviewers", None, &[], true, Some("rev"), false).await,
            "ignore --handle",
        );
        refused(
            cmd_update_group(&client, GROUP, None, None, Some("rev"), Some(true)).await,
            "ignore --handle and --mentionable",
        );
        for mentionable in [true, false] {
            refused(
                cmd_update_group(&client, GROUP, None, None, None, Some(mentionable)).await,
                "ignore --mentionable",
            );
            refused(
                cmd_update_group(&client, GROUP, Some("x"), None, None, Some(mentionable)).await,
                "ignore --mentionable",
            );
        }
        assert!(relay.submitted.lock().unwrap().is_empty());

        cmd_create_group(&client, "reviewers", None, &[], true, None, false)
            .await
            .unwrap();
        let submitted = relay.submitted.lock().unwrap().clone();
        assert_eq!(submitted[0]["kind"], 9007);
        assert!(tag_values(&submitted[0], "mentionable").is_empty());
        assert!(tag_values(&submitted[0], "handle").is_empty());
    }

    /// Create and update carry the handle, in its stored form, and the
    /// setting; a bad handle fails before any relay call.
    #[tokio::test]
    async fn create_and_update_set_handle_and_mentionable() {
        let (client, relay) = relay(vec![GROUPS_EXTENSION, MENTIONABLE_GROUPS_EXTENSION]).await;
        cmd_create_group(
            &client,
            "Reviewers",
            None,
            &[],
            true,
            Some("@Reviewers"),
            true,
        )
        .await
        .unwrap();
        cmd_update_group(&client, GROUP, None, None, Some("design-2"), None)
            .await
            .unwrap();
        let submitted = relay.submitted.lock().unwrap().clone();
        assert_eq!(submitted[0]["kind"], 9007);
        assert_eq!(tag_values(&submitted[0], "channel_type"), vec!["group"]);
        assert_eq!(tag_values(&submitted[0], "handle"), vec!["reviewers"]);
        assert_eq!(tag_values(&submitted[0], "mentionable"), vec!["true"]);
        assert_eq!(submitted[1]["kind"], 9002);
        assert_eq!(tag_values(&submitted[1], "h"), vec![GROUP]);
        assert_eq!(tag_values(&submitted[1], "handle"), vec!["design-2"]);
        assert!(tag_values(&submitted[1], "mentionable").is_empty());
        assert!(tag_values(&submitted[1], "name").is_empty());

        relay.filters.lock().unwrap().clear();
        for bad in ["design team", "", &"x".repeat(65)] {
            let error = cmd_update_group(&client, GROUP, None, None, Some(bad), None)
                .await
                .unwrap_err();
            assert!(matches!(error, CliError::Usage(_)), "{bad:?}: {error:?}");
            let error = cmd_create_group(&client, "r", None, &[], true, Some(bad), false)
                .await
                .unwrap_err();
            assert!(matches!(error, CliError::Usage(_)), "{bad:?}: {error:?}");
        }
        let error = cmd_update_group(&client, GROUP, None, None, None, None)
            .await
            .unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        assert!(relay.filters.lock().unwrap().is_empty());
        assert_eq!(relay.submitted.lock().unwrap().len(), 2);
    }

    /// A handle resolves only to an unarchived, mentionable group, and never
    /// to another channel type. Mutation: drop the `is_group`, archived or
    /// mentionable check → RED.
    #[tokio::test]
    async fn mention_groups_resolve_to_current_mentionable_groups() {
        let (client, state) = relay(vec![GROUPS_EXTENSION, MENTIONABLE_GROUPS_EXTENSION]).await;
        let found = resolve_mention_groups(&client, &["@Reviewers".into(), "reviewers".into()])
            .await
            .unwrap();
        assert_eq!(
            found,
            vec![("reviewers".to_string(), Uuid::parse_str(GROUP).unwrap())]
        );
        let filters = state.filters.lock().unwrap().clone();
        assert!(
            filters.iter().all(
                |f| f["consistency"] == "strong" && strings(f, "#t") == vec![MENTIONABLE_LABEL]
            ),
            "{filters:?}"
        );
        for handle in ["quiet", "retired", "stream", "labeled"] {
            let refusal = "no mentionable group";
            let error = resolve_mention_groups(&client, &[handle.into()])
                .await
                .unwrap_err();
            assert!(error.to_string().contains(refusal), "{handle}: {error}");
        }
        assert!(state.submitted.lock().unwrap().is_empty());

        let (client, old) = relay(vec![GROUPS_EXTENSION]).await;
        let error = resolve_mention_groups(&client, &["reviewers".into()])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(MENTIONABLE_GROUPS_EXTENSION),
            "{error}"
        );
        assert!(old.filters.lock().unwrap().is_empty());
    }

    /// The flags reach the relay through parsing and dispatch, the way the
    /// binary runs them. Mutation: drop a flag from the `Create` or
    /// `Update` dispatch arm → RED.
    #[tokio::test]
    async fn flags_reach_the_relay_through_dispatch() {
        use clap::Parser;
        let (client, relay) = relay(vec![GROUPS_EXTENSION, MENTIONABLE_GROUPS_EXTENSION]).await;
        let run = |argv: &[&str]| {
            let cli = crate::Cli::try_parse_from(argv).unwrap();
            let crate::Cmd::Groups(cmd) = cli.command else {
                panic!("not a groups command");
            };
            dispatch(cmd, &client, &OutputFormat::Json)
        };
        run(&[
            "buzz",
            "groups",
            "create",
            "--name",
            "r",
            "--handle",
            "rev",
            "--mentionable",
            "--admin-adds",
            "false",
        ])
        .await
        .unwrap();
        run(&[
            "buzz",
            "groups",
            "update",
            "--group",
            GROUP,
            "--handle",
            "rev2",
            "--mentionable",
            "false",
        ])
        .await
        .unwrap();
        let submitted = relay.submitted.lock().unwrap().clone();
        assert_eq!(tag_values(&submitted[0], "handle"), vec!["rev"]);
        assert_eq!(tag_values(&submitted[0], "mentionable"), vec!["true"]);
        // `--admin-adds` from main sits beside the mention settings.
        assert_eq!(tag_values(&submitted[0], "admin_adds"), vec!["false"]);
        assert_eq!(tag_values(&submitted[1], "handle"), vec!["rev2"]);
        assert_eq!(tag_values(&submitted[1], "mentionable"), vec!["false"]);
    }

    /// Past the cap the lookup fails rather than report a handle missing.
    /// Mutation: drop the cap check → RED (it would find "reviewers").
    #[tokio::test]
    async fn mention_groups_refuse_past_the_cap() {
        let (client, _) = relay(vec![GROUPS_EXTENSION, MENTIONABLE_GROUPS_EXTENSION]).await;
        let error = resolve_mention_groups_capped(&client, &["reviewers".into()], 1)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, CliError::Other(m) if m.contains("more than 1 channels")),
            "{error:?}"
        );
    }

    /// Mentionable settings read NIP-11 once. Mutation: go back to two
    /// separate checks → RED.
    #[tokio::test]
    async fn settings_checks_read_the_relay_info_once() {
        let (client, relay) = relay(vec![GROUPS_EXTENSION, MENTIONABLE_GROUPS_EXTENSION]).await;
        cmd_update_group(&client, GROUP, None, None, Some("rev"), Some(true))
            .await
            .unwrap();
        assert_eq!(*relay.info_reads.lock().unwrap(), 1);
    }
}
