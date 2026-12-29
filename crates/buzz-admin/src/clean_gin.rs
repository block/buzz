//! Explicit GIN maintenance through the sealed database API.

use anyhow::Result;
use buzz_db::partition::{GinPendingListCleanOptions, GinPendingListCleanReport};
use clap::Args;
use serde::Serialize;

#[derive(Debug, Args)]
pub(crate) struct CleanGinArgs {
    /// GIN index in the connection's current schema; expands partitioned indexes.
    #[arg(long, default_value = "idx_events_tags_gin")]
    index: String,
    /// Clean only this leaf partition table or leaf index name.
    #[arg(long)]
    partition: Option<String>,
    /// List matching indexes and sizes without flushing pending lists.
    #[arg(long)]
    dry_run: bool,
    /// Per-statement budget in seconds, including lock acquisition (1..=600).
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=600))]
    statement_timeout_secs: u64,
}

impl From<CleanGinArgs> for GinPendingListCleanOptions {
    fn from(args: CleanGinArgs) -> Self {
        Self {
            index: args.index,
            partition: args.partition,
            dry_run: args.dry_run,
            statement_timeout_secs: args.statement_timeout_secs,
        }
    }
}

#[derive(Serialize)]
struct CleanGinOutput {
    schema_version: u32,
    report: GinPendingListCleanReport,
}

pub(crate) async fn run(args: CleanGinArgs) -> Result<i32> {
    let db = super::connect_db().await?;
    let report = db.clean_gin_pending_lists(args.into()).await?;
    let failed = report.indexes.iter().any(|index| index.error.is_some());
    println!(
        "{}",
        serde_json::to_string_pretty(&CleanGinOutput {
            schema_version: 1,
            report
        })?
    );
    // Partial completion is visible in JSON, but must never exit as success.
    Ok(if failed { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_defaults_and_explicit_flags() {
        let cli = crate::Cli::try_parse_from(["buzz-admin", "clean-gin-pending-lists"]).unwrap();
        let crate::Command::CleanGinPendingLists(args) = cli.command else {
            panic!("wrong command")
        };
        let opts: GinPendingListCleanOptions = args.into();
        assert_eq!(opts.index, "idx_events_tags_gin");
        assert!(opts.partition.is_none());
        assert!(!opts.dry_run);
        assert_eq!(opts.statement_timeout_secs, 60);

        let cli = crate::Cli::try_parse_from([
            "buzz-admin",
            "clean-gin-pending-lists",
            "--index",
            "custom_tags",
            "--partition",
            "events_p2026_01",
            "--dry-run",
            "--statement-timeout-secs",
            "15",
        ])
        .unwrap();
        let crate::Command::CleanGinPendingLists(args) = cli.command else {
            panic!("wrong command")
        };
        let opts: GinPendingListCleanOptions = args.into();
        assert_eq!(opts.index, "custom_tags");
        assert_eq!(opts.partition.as_deref(), Some("events_p2026_01"));
        assert!(opts.dry_run);
        assert_eq!(opts.statement_timeout_secs, 15);
        for timeout in ["0", "601", "-1", "not-a-number"] {
            assert!(crate::Cli::try_parse_from([
                "buzz-admin",
                "clean-gin-pending-lists",
                "--statement-timeout-secs",
                timeout,
            ])
            .is_err());
        }
    }

    #[test]
    fn output_labels_pages_and_bytes_without_conflating_them() {
        let json = serde_json::to_value(CleanGinOutput {
            schema_version: 1,
            report: GinPendingListCleanReport {
                dry_run: false,
                indexes_matched: 1,
                indexes_cleaned: 1,
                total_pages_cleaned: 3,
                indexes: vec![buzz_db::partition::GinPendingListCleanIndex {
                    schema_name: "public".into(),
                    index_name: "tags_idx".into(),
                    table_name: "messages".into(),
                    size_before_bytes: Some(65536),
                    pages_cleaned: 3,
                    duration_ms: 2,
                    error: None,
                }],
            },
        })
        .unwrap();
        assert_eq!(json["schema_version"], 1);
        let report = &json["report"];
        assert_eq!(report["dry_run"], false);
        assert_eq!(report["indexes_matched"], 1);
        assert_eq!(report["indexes_cleaned"], 1);
        assert_eq!(report["total_pages_cleaned"], 3);
        let item = &report["indexes"][0];
        assert_eq!(item["size_before_bytes"], 65536);
        assert_eq!(item["pages_cleaned"], 3);
        assert_eq!(item["duration_ms"], 2);
        assert!(item["error"].is_null());
        assert!(item.get("bytes_cleaned").is_none());
    }
}
