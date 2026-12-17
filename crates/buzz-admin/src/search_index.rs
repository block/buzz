//! `buzz-admin search-index`: list, start, abort, promote, replace and retire
//! the deployment's OpenSearch message index generations. See
//! `docs/opensearch-search-deployment.md` for when to run each.

use std::time::Duration;

use anyhow::{Context, Result};
use buzz_db::partition::{RestorePostgresFtsOptions, RetirePostgresFtsOptions};
use buzz_db::search_index::{IndexGeneration, IndexState};
use buzz_search::generations::{
    self, GenerationError, PromoteOptions, RetireOptions, Retired, DEFAULT_PROMOTE_MAX_LAG,
    RETIRE_DRAIN_WINDOW,
};
use buzz_search::opensearch::{OpenSearchConfig, SearchIndex};
use clap::Subcommand;
use serde_json::json;

#[derive(Debug, Subcommand)]
pub enum SearchIndexCommand {
    /// Print every recorded generation, its state, and for the `building`
    /// generation (or `active` when no `building` exists) how many communities
    /// its backfill has left.
    List,
    /// Start a zero-downtime blue/green rebuild: record `max(generation) + 1`
    /// as `building` at this build's newest mapping version while the
    /// `active` generation keeps serving, which changes the mapping when the
    /// active one is older. Refuses unless `active`'s backfill is complete,
    /// this build supports its mapping version, and no `building` generation
    /// exists.
    Start,
    /// Abort a `building` generation: fence it (`building` -> `retiring`) and
    /// restore `search_backfill` rows to the `active` generation as complete
    /// in one transaction so `active` is not re-backfilled, then delete its
    /// index and mark it `retired`.
    Abort {
        /// The `building` generation to abort.
        #[arg(long)]
        generation: i64,
    },
    /// Atomically promote a `building` generation to `active` (demoting the
    /// current `active` generation to `retiring` and recording `promoted_at`)
    /// after verifying every enabled safety guard.
    Promote {
        /// The `building` generation to promote.
        #[arg(long)]
        generation: i64,
        /// Override the backfill-complete (`backfill_remaining == 0`) guard.
        #[arg(long)]
        skip_backfill_check: bool,
        /// Override the outbox-drained and live-lag guard.
        #[arg(long)]
        skip_outbox_check: bool,
        /// Override the zero-parked-rows guard for the `building` generation.
        #[arg(long)]
        skip_parked_check: bool,
        /// Override the one-sided OpenSearch document-count parity guard.
        #[arg(long)]
        skip_parity_check: bool,
        /// Maximum allowed age (seconds) of the oldest unparked NULL-generation
        /// outbox row.
        #[arg(long, default_value_t = DEFAULT_PROMOTE_MAX_LAG.as_secs())]
        max_lag_secs: u64,
    },
    /// Record a new, empty generation at this build's mapping version as the
    /// active one; the current one becomes `retiring`. The indexer lease
    /// holder creates the new index and backfills every community into it.
    /// Searches read the new index at once, so serve them from Postgres
    /// (`buzz.relay.search.backend` 0 or 1) until the backfill completes.
    Replace {
        /// The generation active now. The command refuses if another one
        /// is, so running it twice replaces once.
        #[arg(long)]
        active: i64,
    },
    /// Delete a `retiring` generation's index, then mark it `retired` once
    /// the cluster answers that it is gone. Refuses the active generation, and
    /// refuses a promoted-out generation until the 65s drain window has
    /// elapsed unless `--skip-drain-window` is passed.
    Retire {
        /// The generation to retire.
        #[arg(long)]
        generation: i64,
        /// Skip waiting for the post-promote drain window before deleting the
        /// retiring index.
        #[arg(long)]
        skip_drain_window: bool,
    },
    /// Inspect the live catalog status of `idx_events_search_tsv` on `events`.
    PostgresFtsStatus,
    /// Safely drop `idx_events_search_tsv` when OpenSearch is the primary
    /// message search backend. Keeps the `events.search_tsv` column intact so
    /// `events` is never rewritten under a write-blocking lock.
    RetirePostgresFts {
        /// Inspect preconditions and index sizes without dropping anything (default unless `--apply`).
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        /// Execute the bounded-lock drop of `idx_events_search_tsv`.
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
        /// Bypass the OpenSearch active-generation and backfill-complete precondition.
        #[arg(long)]
        skip_opensearch_check: bool,
        /// Bounded `lock_timeout` in seconds (1..=30).
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..=30))]
        lock_timeout_secs: u64,
        /// Bounded `statement_timeout` in seconds (1..=300).
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=300))]
        statement_timeout_secs: u64,
    },
    /// Rebuild `idx_events_search_tsv` online across `events` partitions using
    /// `ON ONLY` + per-partition `CREATE INDEX CONCURRENTLY` + `ATTACH PARTITION`.
    RestorePostgresFts {
        /// Inspect missing partition indexes without building anything (default unless `--apply`).
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        /// Build missing leaf indexes concurrently and attach them to `idx_events_search_tsv`.
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
        /// Bounded `lock_timeout` in seconds (1..=30) for `ON ONLY` and `ATTACH PARTITION`.
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..=30))]
        lock_timeout_secs: u64,
        /// Bounded `statement_timeout` in seconds (1..=3600) for per-partition concurrent builds.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=3600))]
        statement_timeout_secs: u64,
    },
}

pub async fn run(command: SearchIndexCommand) -> Result<i32> {
    let db = crate::connect_db().await?;
    match command {
        SearchIndexCommand::List => {
            let generations = db.search_index_store().all().await?;
            let has_building = generations.iter().any(|g| g.state == IndexState::Building);
            let mut rows = Vec::with_capacity(generations.len());
            let outbox = db.search_outbox_store();
            for generation in &generations {
                let outbox = &outbox;
                let row = describe_for_list(generation, has_building, |gen_id| async move {
                    outbox
                        .backfill_remaining(gen_id)
                        .await
                        .map_err(anyhow::Error::from)
                })
                .await?;
                rows.push(row);
            }
            println!("{}", serde_json::to_string_pretty(&rows)?);
            Ok(0)
        }
        SearchIndexCommand::Start => {
            let index = search_index()?;
            outcome(generations::start(&db, &index).await.map(|building| {
                json!({
                    "building": describe(&building),
                    "next": format!(
                        "the indexer lease holder creates, settles, and backfills generation {}; \
                         run `buzz-admin search-index list` until it shows created true and \
                         backfill_remaining 0, then run `buzz-admin search-index promote --generation {}`",
                        building.generation, building.generation
                    ),
                })
            }))
        }
        SearchIndexCommand::Abort { generation } => {
            let index = search_index()?;
            outcome(generations::abort(&db, &index, generation).await.map(|active| {
                json!({
                    "aborted": generation,
                    "active": active,
                    "note": "building index deleted and marked retired; search_backfill restored to active",
                })
            }))
        }
        SearchIndexCommand::Promote {
            generation,
            skip_backfill_check,
            skip_outbox_check,
            skip_parked_check,
            skip_parity_check,
            max_lag_secs,
        } => {
            let index = search_index()?;
            let options = PromoteOptions {
                skip_backfill_check,
                skip_outbox_check,
                skip_parked_check,
                skip_parity_check,
                max_lag: Duration::from_secs(max_lag_secs),
            };
            outcome(
                generations::promote(&db, &index, generation, options)
                    .await
                    .map(|report| {
                        let parity = report.parity.map(|p| {
                            json!({
                                "active_docs": p.active_docs,
                                "building_docs": p.building_docs,
                            })
                        });
                        json!({
                            "demoted": report.demoted,
                            "active": describe(&report.active),
                            "parity": parity,
                            "next": format!(
                                "relays switch reads within 5s; wait at least {}s then run \
                                 `buzz-admin search-index retire --generation {}`",
                                RETIRE_DRAIN_WINDOW.as_secs(),
                                report.demoted
                            ),
                        })
                    }),
            )
        }
        SearchIndexCommand::Replace { active } => {
            let index = search_index()?;
            outcome(
                generations::replace(&db, &index, active)
                    .await
                    .map(|replacement| {
                        json!({
                            "replaced": active,
                            "active": describe(&replacement),
                            "next": "the indexer lease holder creates and backfills it; \
                                     run `buzz-admin search-index list` until it shows \
                                     created true and backfill_remaining 0",
                        })
                    }),
            )
        }
        SearchIndexCommand::Retire {
            generation,
            skip_drain_window,
        } => {
            let index = search_index()?;
            let options = RetireOptions {
                skip_drain_window,
                ..RetireOptions::default()
            };
            outcome(
                generations::retire_with(&db, &index, generation, options)
                    .await
                    .map(|retired| {
                        json!({
                            "generation": generation,
                            "retired": match retired {
                                Retired::Now => "now",
                                Retired::Already => "already",
                            },
                        })
                    }),
            )
        }
        SearchIndexCommand::PostgresFtsStatus => {
            let status = db.postgres_fts_index_status().await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "schema_version": 1,
                    "ready": status.is_ready(),
                    "status": status,
                }))?
            );
            Ok(0)
        }
        SearchIndexCommand::RetirePostgresFts {
            dry_run: _,
            apply,
            skip_opensearch_check,
            lock_timeout_secs,
            statement_timeout_secs,
        } => {
            let opts = RetirePostgresFtsOptions {
                dry_run: !apply,
                skip_opensearch_check,
                lock_timeout_secs,
                statement_timeout_secs,
            };
            let report = db.retire_postgres_fts_index(opts).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "schema_version": 1,
                    "report": report,
                }))?
            );
            Ok(0)
        }
        SearchIndexCommand::RestorePostgresFts {
            dry_run: _,
            apply,
            lock_timeout_secs,
            statement_timeout_secs,
        } => {
            let opts = RestorePostgresFtsOptions {
                dry_run: !apply,
                lock_timeout_secs,
                statement_timeout_secs,
            };
            let report = db.restore_postgres_fts_index(opts).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "schema_version": 1,
                    "report": report,
                }))?
            );
            Ok(0)
        }
    }
}

/// The configured cluster. These commands name indexes with this build's
/// mapping version, so run the `buzz-admin` of the relay release that
/// should write the new index.
fn search_index() -> Result<SearchIndex> {
    let config = OpenSearchConfig::from_env()
        .map_err(anyhow::Error::msg)?
        .context("BUZZ_OPENSEARCH_URL is not set")?;
    SearchIndex::new(&config).context("create the OpenSearch client")
}

/// Print the result; a refusal exits 1 having changed nothing.
fn outcome(result: Result<serde_json::Value, GenerationError>) -> Result<i32> {
    match result {
        Ok(value) => {
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(0)
        }
        Err(GenerationError::Refused(reason)) => {
            eprintln!("refused: {reason}");
            Ok(1)
        }
        Err(error) => Err(error.into()),
    }
}

fn describe(generation: &IndexGeneration) -> serde_json::Value {
    json!({
        "generation": generation.generation,
        "index": generation.index_name,
        "state": format!("{:?}", generation.state).to_lowercase(),
        "mapping_version": generation.mapping_version,
        "created": generation.created_age.is_some(),
        "promoted": generation.promoted_age.is_some(),
    })
}

async fn describe_for_list<F, Fut>(
    generation: &IndexGeneration,
    has_building: bool,
    backfill_remaining: F,
) -> Result<serde_json::Value>
where
    F: FnOnce(i64) -> Fut,
    Fut: std::future::Future<Output = Result<u64>>,
{
    let mut row = describe(generation);
    row["backfill_remaining"] = match generation.state {
        IndexState::Building => backfill_remaining(generation.generation).await?.into(),
        // While a `building` generation exists, `search_backfill` rows track
        // `building`; `start` guaranteed `active`'s backfill was already 0.
        IndexState::Active if has_building => 0_u64.into(),
        IndexState::Active => backfill_remaining(generation.generation).await?.into(),
        IndexState::Retiring | IndexState::Retired => serde_json::Value::Null,
    };
    Ok(row)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn sample_generation(generation: i64, state: IndexState) -> IndexGeneration {
        IndexGeneration {
            generation,
            index_name: format!("buzz-messages-v4-g{generation}"),
            write_alias: format!("buzz-messages-v4-g{generation}-write"),
            mapping_version: 4,
            state,
            created_age: Some(Duration::from_secs(60)),
            promoted_age: None,
        }
    }

    #[tokio::test]
    async fn list_row_queries_backfill_remaining_for_building_and_active_when_solo() {
        for (gen_id, state, has_building, remaining) in [
            (2, IndexState::Building, true, 5_u64),
            (3, IndexState::Active, false, 1_u64),
        ] {
            let generation = sample_generation(gen_id, state);
            let mut queried = None;
            let row = describe_for_list(&generation, has_building, |id| {
                queried = Some(id);
                async move { Ok(remaining) }
            })
            .await
            .expect("describe_for_list");

            assert_eq!(queried, Some(gen_id));
            assert_eq!(row["backfill_remaining"], json!(remaining));
        }
    }

    #[tokio::test]
    async fn list_row_reports_zero_without_querying_for_active_while_building_exists() {
        let generation = sample_generation(1, IndexState::Active);
        let row = describe_for_list(&generation, true, |id| async move {
            panic!("active generation {id} must not query search_backfill while building exists");
        })
        .await
        .expect("describe_for_list");

        assert_eq!(row["backfill_remaining"], json!(0));
    }

    #[tokio::test]
    async fn list_row_returns_null_without_querying_for_retiring_and_retired() {
        for (gen_id, state) in [(1, IndexState::Retiring), (0, IndexState::Retired)] {
            let generation = sample_generation(gen_id, state);
            let row = describe_for_list(&generation, false, |id| async move {
                panic!("retiring/retired generation {id} must not query backfill_remaining");
            })
            .await
            .expect("describe_for_list");

            assert_eq!(row["backfill_remaining"], serde_json::Value::Null);
        }
    }

    #[tokio::test]
    async fn list_row_propagates_backfill_query_error() {
        let generation = sample_generation(2, IndexState::Active);
        let err = describe_for_list(&generation, false, |_| async {
            Err(anyhow::anyhow!("db unavailable"))
        })
        .await
        .expect_err("error must propagate");

        assert!(err.to_string().contains("db unavailable"));
    }

    #[test]
    fn parses_postgres_fts_lifecycle_subcommands() {
        use clap::Parser;

        let cli = crate::Cli::try_parse_from([
            "buzz-admin",
            "search-index",
            "retire-postgres-fts",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            crate::Command::SearchIndex {
                command: SearchIndexCommand::RetirePostgresFts {
                    dry_run: true,
                    apply: false,
                    skip_opensearch_check: false,
                    lock_timeout_secs: 2,
                    statement_timeout_secs: 30,
                }
            }
        ));

        let cli = crate::Cli::try_parse_from([
            "buzz-admin",
            "search-index",
            "retire-postgres-fts",
            "--apply",
            "--skip-opensearch-check",
            "--lock-timeout-secs",
            "5",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            crate::Command::SearchIndex {
                command: SearchIndexCommand::RetirePostgresFts {
                    apply: true,
                    skip_opensearch_check: true,
                    lock_timeout_secs: 5,
                    ..
                }
            }
        ));

        let cli = crate::Cli::try_parse_from([
            "buzz-admin",
            "search-index",
            "restore-postgres-fts",
            "--apply",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            crate::Command::SearchIndex {
                command: SearchIndexCommand::RestorePostgresFts { apply: true, .. }
            }
        ));

        assert!(crate::Cli::try_parse_from([
            "buzz-admin",
            "search-index",
            "retire-postgres-fts",
            "--dry-run",
            "--apply",
        ])
        .is_err());
        assert!(crate::Cli::try_parse_from([
            "buzz-admin",
            "search-index",
            "restore-postgres-fts",
            "--dry-run",
            "--apply",
        ])
        .is_err());
    }
}
