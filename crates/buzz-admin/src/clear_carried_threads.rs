//! Safe operator inspection and cleanup of carried unread markers on threads.

use anyhow::Result;
use buzz_db::personal_read::{
    CarriedThreadCleanupOptions, DEFAULT_CLEANUP_BATCH_SIZE, MAX_CLEANUP_BATCH_SIZE,
};
use buzz_db::Scope;
use chrono::{DateTime, Utc};
use clap::Args as ClapArgs;

use crate::{connect_db, parse_pubkey_hex, resolve_admin_tenant};

/// Inspect or clear carried thread unread markers in the configured community.
///
/// Defaults to read-only dry-run mode. Pass `--apply` with either `--actor` or
/// `--all-accounts` to mutate rows. Never touches channel rows or manual
/// `mark_unread` rows.
#[derive(Debug, ClapArgs)]
pub struct ClearCarriedThreadsArgs {
    /// Scope to one actor pubkey (bech32 npub or 64-char hex). Required with
    /// `--apply` unless `--all-accounts` is set.
    #[arg(long)]
    pub actor: Option<String>,

    /// Explicitly allow `--apply` to mutate all matching accounts in the
    /// community instead of one `--actor`. Mutually exclusive with `--actor`.
    #[arg(long, default_value_t = false)]
    pub all_accounts: bool,

    /// Mutate rows in bounded transactions. Without `--apply`, only prints the
    /// dry-run inspection report and modifies nothing. Requires `--actor` or
    /// `--all-accounts`.
    #[arg(long, default_value_t = false)]
    pub apply: bool,

    /// Maximum thread rows updated per transaction (1..=1000).
    #[arg(long, default_value_t = DEFAULT_CLEANUP_BATCH_SIZE as u16, value_parser = clap::value_parser!(u16).range(1..=(MAX_CLEANUP_BATCH_SIZE as i64)))]
    pub batch_size: u16,

    /// Allow clearing `marked_unread = true` thread rows (with
    /// `carried_unread_at IS NULL`) ONLY for accounts whose `carry_closed_at`
    /// is still NULL and whose `started_at` is at or after this RFC3339 UTC
    /// timestamp. The timestamp MUST be after the last relay older than
    /// migration 0123 stopped serving. Never touches rows with `unread_from_*`
    /// set.
    #[arg(long)]
    pub legacy_accounts_started_after: Option<String>,
}

pub(crate) fn build_options(
    args: &ClearCarriedThreadsArgs,
) -> std::result::Result<CarriedThreadCleanupOptions, String> {
    let actor = match args.actor.as_deref() {
        Some(raw) => {
            let hex_pk = parse_pubkey_hex(raw)?;
            let bytes = hex::decode(&hex_pk).map_err(|e| format!("invalid pubkey hex: {e}"))?;
            let array: [u8; 32] = bytes
                .try_into()
                .map_err(|_| "pubkey must decode to 32 bytes".to_string())?;
            Some(array)
        }
        None => None,
    };

    if actor.is_some() && args.all_accounts {
        return Err("cannot specify both --actor and --all-accounts".to_string());
    }
    if args.apply && actor.is_none() && !args.all_accounts {
        return Err("--apply requires either --actor or --all-accounts".to_string());
    }

    let legacy_accounts_started_after = match args.legacy_accounts_started_after.as_deref() {
        Some(raw) => {
            let parsed = DateTime::parse_from_rfc3339(raw)
                .map_err(|e| format!("invalid --legacy-accounts-started-after RFC3339: {e}"))?
                .with_timezone(&Utc);
            Some(parsed)
        }
        None => None,
    };

    Ok(CarriedThreadCleanupOptions {
        actor,
        all_accounts: args.all_accounts,
        apply: args.apply,
        batch_size: usize::from(args.batch_size),
        legacy_accounts_started_after,
    })
}

pub async fn run(args: ClearCarriedThreadsArgs) -> Result<i32> {
    let options = match build_options(&args) {
        Ok(options) => options,
        Err(msg) => {
            eprintln!("error: {msg}");
            return Ok(1);
        }
    };

    let db = connect_db().await?;
    let tenant = resolve_admin_tenant(&db).await?;
    let report = db
        .clear_carried_thread_unreads(Scope::Community(tenant.community()), &options)
        .await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTOR: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn rejects_apply_without_actor_or_all_accounts() {
        let args = ClearCarriedThreadsArgs {
            actor: None,
            all_accounts: false,
            apply: true,
            batch_size: DEFAULT_CLEANUP_BATCH_SIZE as u16,
            legacy_accounts_started_after: None,
        };
        assert!(build_options(&args).is_err());
    }

    #[test]
    fn rejects_actor_with_all_accounts() {
        let args = ClearCarriedThreadsArgs {
            actor: Some(ACTOR.to_string()),
            all_accounts: true,
            apply: true,
            batch_size: DEFAULT_CLEANUP_BATCH_SIZE as u16,
            legacy_accounts_started_after: None,
        };
        assert!(build_options(&args).is_err());
    }

    #[test]
    fn accepts_valid_actor_and_rfc3339_floor() {
        let args = ClearCarriedThreadsArgs {
            actor: Some(ACTOR.to_string()),
            all_accounts: false,
            apply: true,
            batch_size: 100,
            legacy_accounts_started_after: Some("2026-12-10T00:00:00Z".to_string()),
        };
        let built = build_options(&args).expect("valid options");
        assert!(built.apply);
        assert!(!built.all_accounts);
        assert_eq!(built.batch_size, 100);
        assert_eq!(built.actor, Some([0xaa; 32]));
        assert!(built.legacy_accounts_started_after.is_some());
    }

    #[test]
    fn accepts_all_accounts_apply_and_unscoped_dry_run() {
        let dry = ClearCarriedThreadsArgs {
            actor: None,
            all_accounts: false,
            apply: false,
            batch_size: DEFAULT_CLEANUP_BATCH_SIZE as u16,
            legacy_accounts_started_after: None,
        };
        assert!(build_options(&dry).is_ok());

        let apply_all = ClearCarriedThreadsArgs {
            actor: None,
            all_accounts: true,
            apply: true,
            batch_size: DEFAULT_CLEANUP_BATCH_SIZE as u16,
            legacy_accounts_started_after: None,
        };
        let built = build_options(&apply_all).expect("valid all-accounts apply");
        assert!(built.apply);
        assert!(built.all_accounts);
        assert_eq!(built.actor, None);
    }

    #[test]
    fn rejects_malformed_rfc3339() {
        let args = ClearCarriedThreadsArgs {
            actor: None,
            all_accounts: false,
            apply: false,
            batch_size: DEFAULT_CLEANUP_BATCH_SIZE as u16,
            legacy_accounts_started_after: Some("not-a-timestamp".to_string()),
        };
        assert!(build_options(&args).is_err());
    }
}
