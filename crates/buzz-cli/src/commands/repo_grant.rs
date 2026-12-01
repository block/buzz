use crate::{client::BuzzClient, error::CliError, RepoGrantArgs, RepoRevokeArgs};
use buzz_core::governance::{
    grant_command_builder, revoke_command_builder, GrantAction, RepoCoordinate,
};
use nostr::{PublicKey, Timestamp};
use uuid::Uuid;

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

async fn resolve_community_id(
    repo: &RepoCoordinate,
    client: &BuzzClient,
) -> Result<Uuid, CliError> {
    let raw = client
        .query(&serde_json::json!({"git_grants": 1, "repo": repo.to_string()}))
        .await?;
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|_| CliError::Other("invalid git_grants response from relay".into()))?;
    value["community_id"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| CliError::Other("relay did not return community_id".into()))
}

pub(super) async fn grant(args: RepoGrantArgs, client: &BuzzClient) -> Result<(), CliError> {
    let repo: RepoCoordinate = args.repo.parse().map_err(CliError::Usage)?;
    let agent = parse_agent(&args.agent)?;
    let level = parse_level(&args.git)?;
    let seconds = parse_duration_seconds(&args.duration)?;
    let expires_at = Timestamp::now()
        .as_secs()
        .checked_add(seconds)
        .ok_or_else(|| CliError::Usage("--for overflows Unix timestamp".into()))?;

    let community_id = resolve_community_id(&repo, client).await?;
    let builder = grant_command_builder(community_id, &repo, &agent, level, expires_at)
        .map_err(CliError::Usage)?;
    let event = client.sign_event(builder).await?;
    let result = client.submit_event(event).await?;
    println!(
        "{}",
        super::parse_write_response(&result, "grant rejected")?
    );
    Ok(())
}

pub(super) async fn revoke(args: RepoRevokeArgs, client: &BuzzClient) -> Result<(), CliError> {
    let repo: RepoCoordinate = args.repo.parse().map_err(CliError::Usage)?;
    let grant_id = args
        .grant
        .as_deref()
        .map(|s| {
            s.parse::<Uuid>()
                .map_err(|_| CliError::Usage("--grant must be a UUID".into()))
        })
        .transpose()?;
    let agent = args.agent.as_deref().map(parse_agent).transpose()?;

    let community_id = resolve_community_id(&repo, client).await?;
    let builder = revoke_command_builder(community_id, &repo, grant_id, agent.as_ref())
        .map_err(CliError::Usage)?;
    let event = client.sign_event(builder).await?;
    let result = client.submit_event(event).await?;
    println!(
        "{}",
        super::parse_write_response(&result, "revoke rejected")?
    );
    Ok(())
}

pub(super) async fn list(repo: String, client: &BuzzClient) -> Result<(), CliError> {
    let repo: RepoCoordinate = repo.parse().map_err(CliError::Usage)?;
    let raw = client
        .query(&serde_json::json!({"git_grants": 1, "repo": repo.to_string()}))
        .await?;
    println!("{raw}");
    Ok(())
}
