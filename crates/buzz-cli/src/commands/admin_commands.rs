use buzz_core::channel::{canonical_channel_name, OPERATOR_COMMAND_TAG};
use clap::{Args, Subcommand};
use nostr::Tag;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{client::BuzzClient, error::CliError};

#[derive(Args)]
pub(crate) struct AdminCommandsArgs {
    /// Host of the target community. Point --relay at the admin API origin.
    #[arg(long)]
    community: String,
    #[command(subcommand)]
    action: Action,
}

#[derive(Args)]
struct RenameArgs {
    /// Request ID. Reuse it when retrying the same proposal.
    #[arg(long)]
    id: Uuid,
    /// ID of the listed channel.
    #[arg(long)]
    channel: Uuid,
    /// Current channel name, exactly as stored.
    #[arg(long)]
    from: String,
    /// New channel name.
    #[arg(long)]
    name: String,
}

impl RenameArgs {
    fn body(&self) -> Value {
        json!({
            "channel_id": self.channel,
            "expected_name": self.from,
            "new_name": canonical_channel_name(&self.name),
        })
    }
}

#[derive(Subcommand)]
enum Action {
    /// Propose a rename for another relay operator to review.
    ProposeRename(RenameArgs),
    /// Inspect the proposal, approval and execution receipt.
    Show {
        #[arg(long)]
        id: Uuid,
    },
    /// Approve the exact rename from another operator, then run it.
    ApproveRename(RenameArgs),
    /// Run an approved rename or recover its receipt after an interruption.
    RunRename {
        #[arg(long)]
        id: Uuid,
    },
}

pub(crate) async fn dispatch(args: AdminCommandsArgs, client: &BuzzClient) -> Result<(), CliError> {
    let host = buzz_core::tenant::validate_community_host(&args.community)
        .map_err(|reason| CliError::Usage(reason.into()))?;
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("communityHost", &host)
        .finish();
    let response = match args.action {
        Action::ProposeRename(rename) => {
            let path = format!(
                "/api/admin/v1/commands/{}/propose_rename?{query}",
                rename.id
            );
            client.post_json_authed(&path, &rename.body()).await?
        }
        Action::Show { id } => client.get_authed(&inspect_path(id, &query)).await?,
        Action::ApproveRename(rename) => {
            let path = format!(
                "/api/admin/v1/commands/{}/approve_rename?{query}",
                rename.id
            );
            let approved = client.post_json_authed(&path, &rename.body()).await?;
            run_rename(client, rename.id, &query, approved).await?
        }
        Action::RunRename { id } => {
            let proposal = client.get_authed(&inspect_path(id, &query)).await?;
            run_rename(client, id, &query, proposal).await?
        }
    };
    println!("{response}");
    Ok(())
}

fn inspect_path(id: Uuid, query: &str) -> String {
    format!("/api/admin/v1/commands/{id}?{query}")
}

#[derive(serde::Deserialize)]
struct RenameReceipt {
    kind: String,
    channel_id: Uuid,
    new_name: String,
    approved_by: Option<String>,
    executed_event_id: Option<String>,
}

async fn run_rename(
    client: &BuzzClient,
    id: Uuid,
    query: &str,
    proposal: String,
) -> Result<String, CliError> {
    let receipt: RenameReceipt = serde_json::from_str(&proposal)
        .map_err(|error| CliError::Other(format!("invalid operator command receipt: {error}")))?;
    if receipt.kind != "rename_channel" || receipt.approved_by.is_none() {
        return Err(CliError::Usage(
            "the request is not an approved rename".into(),
        ));
    }
    if receipt.executed_event_id.is_some() {
        return Ok(proposal);
    }
    let builder = buzz_sdk::build_update_channel(
        receipt.channel_id,
        Some(&receipt.new_name),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .map_err(|error| CliError::Usage(error.to_string()))?;
    let tag = Tag::parse([OPERATOR_COMMAND_TAG, &id.to_string()])
        .map_err(|error| CliError::Other(error.to_string()))?;
    let event = client.sign_event(builder.tags([tag])).await?;
    let path = format!("/api/admin/v1/commands/{id}/run_rename?{query}");
    client.post_json_authed(&path, &json!(event)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_documented_approval_command() {
        let cli = crate::Cli::try_parse_from([
            "buzz",
            "--relay",
            "https://admin.example.org",
            "admin-commands",
            "--community",
            "chat.example.org",
            "approve-rename",
            "--id",
            "019590d4-a6d7-7e16-8ab6-25857e8ae077",
            "--channel",
            "327083dd-ed10-4afa-9c7e-c92f860fafb6",
            "--from",
            "old-name",
            "--name",
            "new-name",
        ])
        .expect("parse documented invocation");
        let crate::Cmd::AdminCommands(args) = cli.command else {
            panic!("expected admin commands");
        };
        assert_eq!(args.community, "chat.example.org");
        let Action::ApproveRename(rename) = args.action else {
            panic!("expected a rename approval");
        };
        assert_eq!(rename.body()["expected_name"], "old-name");
        assert_eq!(rename.body()["new_name"], "new-name");
    }
}
