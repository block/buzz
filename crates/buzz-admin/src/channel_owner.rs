//! Make a person an owner of a channel through the relay admin API.
//!
//! A user record does not prove the key belongs to a person, or to the person
//! you mean: confirm who holds the key before granting.
use std::path::PathBuf;

use anyhow::{ensure, Context, Result};
use clap::Args as ClapArgs;
use nostr::Keys;
use serde_json::Value;
use uuid::Uuid;

use crate::nip_fi_policy::{endpoint, read_bounded, signed_exchange};

const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Explicit admin destination, operator signing key and grant.
#[derive(Debug, ClapArgs)]
#[command(group(clap::ArgGroup::new("channel").required(true).args(["channel_id", "channel_name"])))]
pub struct Args {
    /// The relay's admin origin: `BUZZ_ADMIN_HOST`, with its scheme.
    #[arg(long)]
    origin: String,
    #[arg(long)]
    key_file: PathBuf,
    /// The community's host.
    #[arg(long)]
    host: String,
    /// The key to make owner (hex). Confirm who holds it first.
    #[arg(long)]
    pubkey: String,
    /// The channel, by id.
    #[arg(long)]
    channel_id: Option<Uuid>,
    /// The channel, by name. Several matches print their ids to choose from.
    #[arg(long)]
    channel_name: Option<String>,
    /// Shown in the audit record.
    #[arg(long)]
    reason: Option<String>,
    /// Request ID. Reuse the printed one to recover a lost response; a new
    /// one is generated when omitted.
    #[arg(long)]
    request_id: Option<Uuid>,
}

/// The grant's URL and JSON body, in the shape the relay's route decodes.
fn request(args: &Args, request_id: Uuid) -> Result<(url::Url, Vec<u8>)> {
    let mut url = endpoint(&args.origin, "/api/admin/v1/members")?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("invalid admin origin"))?
        .push(&args.pubkey.to_ascii_lowercase())
        .push("channel-owner");
    url.query_pairs_mut()
        .append_pair("communityHost", &args.host);
    let body = serde_json::to_vec(&serde_json::json!({
        "requestId": request_id,
        "channelId": &args.channel_id,
        "channelName": &args.channel_name,
        "reason": &args.reason,
    }))?;
    Ok((url, body))
}

/// Run the signed grant and print the relay's JSON answer. Exits 0 when the
/// grant applied or replayed, 1 for a refusal.
pub async fn run(args: Args) -> Result<i32> {
    ensure!(
        args.pubkey.len() == 64 && args.pubkey.bytes().all(|b| b.is_ascii_hexdigit()),
        "pubkey must be 64 hex characters"
    );
    let request_id = args.request_id.unwrap_or_else(Uuid::new_v4);
    ensure!(!request_id.is_nil(), "request-id must not be nil");
    let (url, body) = request(&args, request_id)?;
    // Printed before sending, so a lost response can be recovered.
    eprintln!("request_id: {request_id}");
    let secret = read_bounded(&args.key_file, 1024)?;
    let keys = std::str::from_utf8(&secret)
        .ok()
        .and_then(|s| Keys::parse(s.trim()).ok())
        .context("invalid operator key file")?;
    let correlation = format!("--request-id {request_id}");
    let (status, bytes) =
        signed_exchange(&keys, url, Some(body), &correlation, MAX_RESPONSE_BYTES).await?;
    let value: Value = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "unconfirmed: invalid JSON response (HTTP {}); retry with {correlation}",
            status.as_u16()
        )
    })?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(if status.is_success() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    /// The relay decodes `communityHost` and the camelCase body with
    /// `deny_unknown_fields`, so any other spelling is a 400 before
    /// authorization.
    #[test]
    fn the_request_uses_the_names_the_relay_route_decodes() {
        let pubkey = "ab".repeat(32);
        let cli = Cli::parse_from([
            "channel-owner",
            "--origin",
            "https://admin.example",
            "--key-file",
            "/dev/null",
            "--host",
            "team.example",
            "--pubkey",
            &pubkey,
            "--channel-name",
            "general",
        ]);
        let request_id = Uuid::new_v4();
        let (url, body) = request(&cli.args, request_id).expect("request");
        assert_eq!(
            url.as_str(),
            format!(
                "https://admin.example/api/admin/v1/members/{pubkey}/channel-owner?communityHost=team.example"
            )
        );
        let body: Value = serde_json::from_slice(&body).expect("json body");
        assert_eq!(
            body,
            serde_json::json!({
                "requestId": request_id,
                "channelId": null,
                "channelName": "general",
                "reason": null,
            })
        );
    }
}
