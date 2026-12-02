//! `buzz groups`: groups are named lists of people, kept as channels of type
//! `group` (NOSTR.md, "Groups"). A group is always open, only its owners and
//! admins add people, and its members are people, never agents; the relay
//! enforces all three. Ordinary channel reads leave groups out, so these
//! commands ask for them with `#t:["group"]` or by ID.

use uuid::Uuid;

use crate::client::{extract_d_tag, extract_p_tags, print_create_response, BuzzClient};
use crate::commands::channels::{
    cmd_add_channel_member, cmd_remove_channel_member, cmd_update_channel, relay_supports,
    ChannelSummary,
};
use crate::error::CliError;
use crate::validate::validate_uuid;

/// The NIP-11 extension a relay advertises when it supports groups.
const GROUPS_EXTENSION: &str = "buzz-groups";

/// The channel type of a group.
const GROUP_TYPE: &str = "group";

/// Most kind:39002 memberships `groups list --member` reads.
const MAX_LISTED_MEMBERSHIPS: u32 = 10_000;

/// Whether `event` (a kind:39000) describes a group. The first `t` tag is
/// the channel type; a `group` label on an older channel does not count.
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

/// The kind:39000 of the group with this ID, or `None` when no group has it
/// (no channel, or a channel of another type).
async fn group_metadata(
    client: &BuzzClient,
    group_id: &str,
) -> Result<Option<serde_json::Value>, CliError> {
    validate_uuid(group_id)?;
    let metadata = client
        .query_paginated(
            serde_json::json!({"kinds": [39000], "#d": [group_id], "limit": 1}),
            1,
        )
        .await?;
    Ok(metadata
        .into_iter()
        .next()
        .filter(|event| is_group(&ChannelSummary::from_event(event))))
}

/// Refuses a change to `group_id` unless it is a group, so the group
/// commands never edit an ordinary channel.
async fn require_group(client: &BuzzClient, group_id: &str) -> Result<(), CliError> {
    match group_metadata(client, group_id).await? {
        Some(_) => Ok(()),
        None => Err(CliError::Usage(format!("no group has ID {group_id}"))),
    }
}

/// Create a group; the caller becomes its owner, and `members` join it.
pub async fn cmd_create_group(
    client: &BuzzClient,
    name: &str,
    description: Option<&str>,
    members: &[String],
) -> Result<(), CliError> {
    require_groups_support(client).await?;
    let group_id = Uuid::new_v4();
    let members: Vec<&str> = members.iter().map(String::as_str).collect();
    let builder = buzz_sdk::build_create_group(group_id, name, description, &members)
        .map_err(|e| CliError::Usage(format!("{e}")))?;
    let event = client.sign_event(builder).await?;
    let resp = client.submit_event(event).await?;
    print_create_response(&resp, "group_id", &group_id.to_string());
    Ok(())
}

/// List groups: every group in the community, or with `member` only the
/// ones the caller belongs to. Archived groups only with `include_archived`.
pub async fn cmd_list_groups(
    client: &BuzzClient,
    member: bool,
    include_archived: bool,
    limit: u32,
) -> Result<(), CliError> {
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
    let groups: Vec<ChannelSummary> = events.iter().map(ChannelSummary::from_event).collect();
    println!(
        "{}",
        serde_json::to_string(&groups)
            .map_err(|e| CliError::Other(format!("serializing groups: {e}")))?
    );
    Ok(())
}

/// Print one group with its members and their roles, or `null` when no
/// group has this ID.
pub async fn cmd_get_group(client: &BuzzClient, group_id: &str) -> Result<(), CliError> {
    let Some(event) = group_metadata(client, group_id).await? else {
        println!("null");
        return Ok(());
    };
    let members = client
        .query_paginated(
            serde_json::json!({"kinds": [39002], "#d": [group_id], "limit": 1}),
            1,
        )
        .await?;
    let mut group = serde_json::to_value(ChannelSummary::from_event(&event))
        .map_err(|e| CliError::Other(format!("serializing group: {e}")))?;
    group["members"] =
        serde_json::Value::Array(members.first().map(extract_p_tags).unwrap_or_default());
    println!("{group}");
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
    require_group(client, group_id).await?;
    cmd_update_channel(
        client,
        group_id,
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

/// Add people to a group, as members or with `admin`. Owners and admins
/// only; the relay refuses agents.
pub async fn cmd_add_group_members(
    client: &BuzzClient,
    group_id: &str,
    pubkeys: &[String],
    pubkeys_file: Option<&str>,
    admin: bool,
) -> Result<(), CliError> {
    require_group(client, group_id).await?;
    cmd_add_channel_member(
        client,
        group_id,
        pubkeys,
        pubkeys_file,
        admin.then_some("admin"),
    )
    .await
}

pub async fn dispatch(cmd: crate::GroupsCmd, client: &BuzzClient) -> Result<(), CliError> {
    use crate::GroupsCmd;
    match cmd {
        GroupsCmd::Create {
            name,
            description,
            member,
        } => cmd_create_group(client, &name, description.as_deref(), &member).await,
        GroupsCmd::List {
            member,
            include_archived,
            limit,
        } => cmd_list_groups(client, member, include_archived, limit).await,
        GroupsCmd::Get { group } => cmd_get_group(client, &group).await,
        GroupsCmd::Update {
            group,
            name,
            description,
        } => cmd_update_group(client, &group, name.as_deref(), description.as_deref()).await,
        GroupsCmd::Add {
            group,
            pubkey,
            pubkeys_file,
            admin,
        } => cmd_add_group_members(client, &group, &pubkey, pubkeys_file.as_deref(), admin).await,
        GroupsCmd::Remove { group, pubkey } => {
            require_group(client, &group).await?;
            cmd_remove_channel_member(client, &group, &pubkey).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first `t` tag is the type: an older channel labeled `group` is
    /// not a group.
    #[test]
    fn only_the_group_type_is_a_group() {
        let group = serde_json::json!({"tags": [["d", "x"], ["t", "group"]]});
        let labeled = serde_json::json!({"tags": [["d", "x"], ["t", "stream"], ["t", "group"]]});
        assert!(is_group(&ChannelSummary::from_event(&group)));
        assert!(!is_group(&ChannelSummary::from_event(&labeled)));
    }
}
