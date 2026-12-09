//! Per-community members-only admission through the operator API.
use std::path::PathBuf;

use anyhow::{ensure, Context, Result};
use clap::{Args as ClapArgs, Subcommand};
use nostr::Keys;
use uuid::Uuid;

use crate::nip_fi_policy::{endpoint, read_bounded, signed_call};

const PATH: &str = "/operator/communities/membership-policy";

/// Explicit operator destination and signing key.
#[derive(Debug, ClapArgs)]
pub struct Args {
    #[arg(long)]
    origin: String,
    #[arg(long)]
    key_file: PathBuf,
    #[arg(long)]
    community_id: Uuid,
    #[arg(long)]
    host: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Admit only roster members, and drop live non-member sessions.
    Close,
    /// Admit anyone the deployment admits.
    Open,
    /// Print the stored and effective setting.
    Status,
}

/// Run one signed call and print the relay's JSON answer.
pub async fn run(args: Args) -> Result<i32> {
    ensure!(!args.community_id.is_nil(), "community-id must not be nil");
    let canonical =
        crate::communities::normalize_host_authority(&args.host).map_err(anyhow::Error::msg)?;
    ensure!(
        canonical == args.host,
        "host must be a canonical lowercase authority"
    );
    let mut url = endpoint(&args.origin, PATH)?;
    let body = match args.command {
        Command::Close | Command::Open => Some(serde_json::to_vec(&serde_json::json!({
            "community_id": args.community_id,
            "expected_host": args.host,
            "require_relay_membership": matches!(args.command, Command::Close),
        }))?),
        Command::Status => {
            url.query_pairs_mut()
                .append_pair("community_id", &args.community_id.to_string())
                .append_pair("expected_host", &args.host);
            None
        }
    };
    let secret = read_bounded(&args.key_file, 1024)?;
    let keys = std::str::from_utf8(&secret)
        .ok()
        .and_then(|s| Keys::parse(s.trim()).ok())
        .context("invalid operator key file")?;
    let value = signed_call(&keys, url, body).await?;
    ensure!(
        value["community_id"].as_str() == Some(args.community_id.to_string().as_str())
            && value["require_relay_membership"].is_boolean(),
        "unconfirmed: invalid membership policy response"
    );
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run_with_host(host: &str) -> String {
        run(Args {
            origin: "http://127.0.0.1:1".into(),
            key_file: PathBuf::from("/nonexistent/operator.key"),
            community_id: Uuid::new_v4(),
            host: host.into(),
            command: Command::Status,
        })
        .await
        .unwrap_err()
        .to_string()
    }

    #[tokio::test]
    async fn ported_and_ipv6_hosts_pass_validation() {
        for host in ["localhost:3000", "[::1]", "[::1]:8443"] {
            let error = run_with_host(host).await;
            assert!(!error.contains("canonical"), "{host}: {error}");
        }
        for host in ["Localhost:3000", "relay.example:443"] {
            let error = run_with_host(host).await;
            assert!(error.contains("canonical"), "{host}: {error}");
        }
    }
}
