use crate::{client::BuzzClient, error::CliError, RepoGrantArgs, RepoRevokeArgs};
use buzz_core::governance::{
    grant_command_builder, revoke_command_builder, GrantAction, GrantScope, RepoCoordinate,
};
use nostr::{PublicKey, Timestamp};
use serde::Deserialize;

fn parse_duration_seconds(value: &str) -> Result<u64, CliError> {
    let bad = || CliError::Usage("--for must be a positive duration such as 30m, 2h, or 7d".into());
    if !value.is_ascii() {
        return Err(bad());
    }
    let (digits, unit) = value.split_at(value.len().saturating_sub(1));
    let multiplier = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 604800,
        _ => return Err(bad()),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .filter(|n| *n > 0)
        .ok_or_else(bad)
}

fn parse_level(s: &str) -> Result<GrantAction, CliError> {
    match s {
        "read" => Ok(GrantAction::Read),
        "push" => Ok(GrantAction::Push),
        "manage" => Ok(GrantAction::Manage),
        _ => Err(CliError::Usage(
            "--git must be read, push, or manage".into(),
        )),
    }
}

fn parse_agent(hex: &str) -> Result<PublicKey, CliError> {
    let key = PublicKey::from_hex(hex).map_err(|_| {
        CliError::Usage("--agent must be a lowercase hexadecimal public key".into())
    })?;
    if key.to_hex() != hex {
        return Err(CliError::Usage(
            "--agent must be a lowercase hexadecimal public key".into(),
        ));
    }
    Ok(key)
}

fn scope(repo: Option<String>, all: bool) -> Result<GrantScope, CliError> {
    match (repo, all) {
        (Some(repo), false) => Ok(GrantScope::Repo(repo.parse().map_err(CliError::Usage)?)),
        (None, true) => Ok(GrantScope::Community),
        _ => Err(CliError::Usage(
            "pass exactly one of --repo or --all".into(),
        )),
    }
}

async fn submit(
    builder: nostr::EventBuilder,
    client: &BuzzClient,
    refused: &str,
) -> Result<(), CliError> {
    let event = client.sign_event(builder).await?;
    let result = client.submit_event(event).await?;
    println!("{}", super::parse_write_response(&result, refused)?);
    Ok(())
}

pub(super) async fn grant(args: RepoGrantArgs, client: &BuzzClient) -> Result<(), CliError> {
    let scope = scope(args.repo, args.all)?;
    let agent = parse_agent(&args.agent)?;
    let level = parse_level(&args.git)?;
    let expires_at = args
        .duration
        .as_deref()
        .map(|d| {
            Timestamp::now()
                .as_secs()
                .checked_add(parse_duration_seconds(d)?)
                .ok_or_else(|| CliError::Usage("--for overflows Unix timestamp".into()))
        })
        .transpose()?;
    let community = super::governance::community_id(client).await?;
    let builder = grant_command_builder(community, &scope, &agent, level, expires_at)
        .map_err(CliError::Usage)?;
    submit(builder, client, "grant rejected").await
}

pub(super) async fn revoke(args: RepoRevokeArgs, client: &BuzzClient) -> Result<(), CliError> {
    let scope = scope(args.repo, args.all)?;
    let id = args.grant.as_bytes();
    if id.len() != 64 || !id.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(CliError::Usage(
            "--grant must be the grant's lowercase event ID".into(),
        ));
    }
    let community = super::governance::community_id(client).await?;
    let builder =
        revoke_command_builder(community, &scope, &args.grant).map_err(CliError::Usage)?;
    submit(builder, client, "revoke rejected").await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantsResponse {
    git_grants: u32,
    repo: String,
    #[serde(rename = "community_id")]
    _community_id: uuid::Uuid,
    #[serde(rename = "grants")]
    _grants: Vec<GrantRow>,
    #[serde(default, rename = "truncated")]
    _truncated: bool,
}

#[derive(Deserialize)]
struct GrantRow {
    #[serde(rename = "id")]
    _id: nostr::EventId,
    #[serde(rename = "scope")]
    _scope: String,
    #[serde(rename = "owner")]
    _owner: PublicKey,
    #[serde(rename = "agent")]
    _agent: PublicKey,
    #[serde(rename = "level")]
    _level: GrantAction,
    #[serde(rename = "expires_at")]
    _expires_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(rename = "created_at")]
    _created_at: chrono::DateTime<chrono::Utc>,
}

pub(super) async fn list(repo: String, client: &BuzzClient) -> Result<(), CliError> {
    let repo = repo
        .parse::<RepoCoordinate>()
        .map_err(CliError::Usage)?
        .to_string();
    let raw = client
        .query(&serde_json::json!({"git_grants": 1, "repo": repo}))
        .await?;
    let invalid = || CliError::Protocol("expected a version 1 Git grant list for this repo".into());
    let response: GrantsResponse = serde_json::from_str(&raw).map_err(|_| invalid())?;
    if response.git_grants != 1 || response.repo != repo {
        return Err(invalid());
    }
    println!("{raw}");
    Ok(())
}
