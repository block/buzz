//! Bounded online GIN storage-parameter tuning through the sealed database API.

use anyhow::Result;
use buzz_db::partition::{
    GinIndexTuneOptions, GinIndexTuneReport, EVENTS_TAGS_GIN_INDEX_NAME,
    MAX_GIN_PENDING_LIST_LIMIT_KB, MIN_GIN_PENDING_LIST_LIMIT_KB,
};
use clap::Args;
use serde::Serialize;

#[derive(Debug, Args)]
pub(crate) struct TuneGinArgs {
    /// GIN index in the connection's current schema; expands partitioned indexes.
    #[arg(long, default_value = EVENTS_TAGS_GIN_INDEX_NAME)]
    index: String,
    /// Tune only this leaf partition table or leaf index name.
    #[arg(long)]
    partition: Option<String>,
    /// Set `gin_pending_list_limit` in KiB (64..=65536). Recommended: 256 or 512.
    #[arg(
        long,
        conflicts_with = "reset",
        value_parser = clap::value_parser!(u32).range(
            i64::from(MIN_GIN_PENDING_LIST_LIMIT_KB)..=i64::from(MAX_GIN_PENDING_LIST_LIMIT_KB)
        )
    )]
    pending_list_limit_kb: Option<u32>,
    /// Set `fastupdate` (`true` or `false`).
    #[arg(long, conflicts_with = "reset")]
    fastupdate: Option<bool>,
    /// Reset `fastupdate` and `gin_pending_list_limit` back to PostgreSQL defaults.
    #[arg(long)]
    reset: bool,
    /// Skip calling `gin_clean_pending_list` after applying tuning to each leaf.
    #[arg(long)]
    no_clean_pending_lists: bool,
    /// Inspect current `reloptions` without mutating any index (default unless `--apply` is passed).
    #[arg(long, conflicts_with = "apply")]
    dry_run: bool,
    /// Apply the requested GIN storage parameters to matched leaf indexes.
    #[arg(long, conflicts_with = "dry_run")]
    apply: bool,
    /// Per-leaf `lock_timeout` in seconds (1..=30).
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..=30))]
    lock_timeout_secs: u64,
    /// Per-leaf `statement_timeout` in seconds (1..=600).
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=600))]
    statement_timeout_secs: u64,
}

impl From<TuneGinArgs> for GinIndexTuneOptions {
    fn from(args: TuneGinArgs) -> Self {
        Self {
            index: args.index,
            partition: args.partition,
            fastupdate: args.fastupdate,
            pending_list_limit_kb: args.pending_list_limit_kb,
            reset: args.reset,
            clean_pending_lists: !args.no_clean_pending_lists,
            dry_run: !args.apply,
            lock_timeout_secs: args.lock_timeout_secs,
            statement_timeout_secs: args.statement_timeout_secs,
        }
    }
}

#[derive(Serialize)]
struct TuneGinOutput {
    schema_version: u32,
    report: GinIndexTuneReport,
}

pub(crate) async fn run(args: TuneGinArgs) -> Result<i32> {
    let db = super::connect_db().await?;
    let report = db.tune_gin_index(args.into()).await?;
    let failed = report.indexes.iter().any(|index| index.error.is_some());
    println!(
        "{}",
        serde_json::to_string_pretty(&TuneGinOutput {
            schema_version: 1,
            report
        })?
    );
    Ok(if failed { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_defaults_apply_and_conflicts() {
        let cli = crate::Cli::try_parse_from(["buzz-admin", "tune-gin-index"]).unwrap();
        let crate::Command::TuneGinIndex(args) = cli.command else {
            panic!("wrong command")
        };
        let opts: GinIndexTuneOptions = args.into();
        assert_eq!(opts.index, EVENTS_TAGS_GIN_INDEX_NAME);
        assert!(opts.dry_run);
        assert!(opts.clean_pending_lists);
        assert_eq!(opts.lock_timeout_secs, 2);
        assert_eq!(opts.statement_timeout_secs, 60);

        let cli = crate::Cli::try_parse_from([
            "buzz-admin",
            "tune-gin-index",
            "--pending-list-limit-kb",
            "512",
            "--fastupdate",
            "true",
            "--partition",
            "events_p2026_12",
            "--no-clean-pending-lists",
            "--apply",
            "--lock-timeout-secs",
            "5",
            "--statement-timeout-secs",
            "120",
        ])
        .unwrap();
        let crate::Command::TuneGinIndex(args) = cli.command else {
            panic!("wrong command")
        };
        let opts: GinIndexTuneOptions = args.into();
        assert!(!opts.dry_run);
        assert_eq!(opts.pending_list_limit_kb, Some(512));
        assert_eq!(opts.fastupdate, Some(true));
        assert_eq!(opts.partition.as_deref(), Some("events_p2026_12"));
        assert!(!opts.clean_pending_lists);
        assert_eq!(opts.lock_timeout_secs, 5);
        assert_eq!(opts.statement_timeout_secs, 120);

        // Mutually exclusive flags and out-of-range limits must be rejected.
        for bad in [
            vec!["buzz-admin", "tune-gin-index", "--dry-run", "--apply"],
            vec![
                "buzz-admin",
                "tune-gin-index",
                "--reset",
                "--pending-list-limit-kb",
                "512",
            ],
            vec![
                "buzz-admin",
                "tune-gin-index",
                "--pending-list-limit-kb",
                "32",
            ],
            vec!["buzz-admin", "tune-gin-index", "--lock-timeout-secs", "0"],
            vec!["buzz-admin", "tune-gin-index", "--lock-timeout-secs", "31"],
        ] {
            assert!(
                crate::Cli::try_parse_from(bad.clone()).is_err(),
                "expected error for {bad:?}"
            );
        }
    }
}
