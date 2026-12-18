use anyhow::Result;
use buzz_db::partition::{
    GinIndexTuneOptions, GinIndexTuneReport, DEFAULT_GIN_LOCK_RETRIES,
    DEFAULT_GIN_LOCK_RETRY_BACKOFF_MS, DEFAULT_GIN_LOCK_TIMEOUT_MS, EVENTS_TAGS_GIN_INDEX_NAME,
    MAX_GIN_LOCK_RETRIES, MAX_GIN_LOCK_RETRY_BACKOFF_MS, MAX_GIN_LOCK_TIMEOUT_MS,
    MAX_GIN_PENDING_LIST_LIMIT_KB, MIN_GIN_LOCK_RETRY_BACKOFF_MS, MIN_GIN_LOCK_TIMEOUT_MS,
    MIN_GIN_PENDING_LIST_LIMIT_KB,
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
    /// Per-attempt `lock_timeout` in milliseconds (10..=30000).
    #[arg(
        long,
        default_value_t = DEFAULT_GIN_LOCK_TIMEOUT_MS,
        value_parser = clap::value_parser!(u64).range(MIN_GIN_LOCK_TIMEOUT_MS..=MAX_GIN_LOCK_TIMEOUT_MS)
    )]
    lock_timeout_ms: u64,
    /// Maximum retries after a `55P03` lock timeout on a leaf `ALTER INDEX` (0..=20).
    #[arg(
        long,
        default_value_t = DEFAULT_GIN_LOCK_RETRIES,
        value_parser = clap::value_parser!(u32).range(0..=i64::from(MAX_GIN_LOCK_RETRIES))
    )]
    lock_retries: u32,
    /// Base backoff in milliseconds for bounded jittered lock-timeout retries (1..=5000).
    #[arg(
        long,
        default_value_t = DEFAULT_GIN_LOCK_RETRY_BACKOFF_MS,
        value_parser = clap::value_parser!(u64).range(
            MIN_GIN_LOCK_RETRY_BACKOFF_MS..=MAX_GIN_LOCK_RETRY_BACKOFF_MS
        )
    )]
    lock_retry_backoff_ms: u64,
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
            lock_timeout_ms: args.lock_timeout_ms,
            max_lock_retries: args.lock_retries,
            lock_retry_backoff_ms: args.lock_retry_backoff_ms,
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
        assert_eq!(opts.lock_timeout_ms, DEFAULT_GIN_LOCK_TIMEOUT_MS);
        assert_eq!(opts.max_lock_retries, DEFAULT_GIN_LOCK_RETRIES);
        assert_eq!(
            opts.lock_retry_backoff_ms,
            DEFAULT_GIN_LOCK_RETRY_BACKOFF_MS
        );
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
            "--lock-timeout-ms",
            "150",
            "--lock-retries",
            "5",
            "--lock-retry-backoff-ms",
            "200",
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
        assert_eq!(opts.lock_timeout_ms, 150);
        assert_eq!(opts.max_lock_retries, 5);
        assert_eq!(opts.lock_retry_backoff_ms, 200);
        assert_eq!(opts.statement_timeout_secs, 120);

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
            vec!["buzz-admin", "tune-gin-index", "--lock-timeout-ms", "9"],
            vec!["buzz-admin", "tune-gin-index", "--lock-timeout-ms", "30001"],
            vec!["buzz-admin", "tune-gin-index", "--lock-retries", "21"],
            vec![
                "buzz-admin",
                "tune-gin-index",
                "--lock-retry-backoff-ms",
                "0",
            ],
            vec![
                "buzz-admin",
                "tune-gin-index",
                "--lock-retry-backoff-ms",
                "5001",
            ],
        ] {
            assert!(
                crate::Cli::try_parse_from(bad.clone()).is_err(),
                "expected error for {bad:?}"
            );
        }
    }
}
