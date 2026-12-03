//! `buzz-admin search-index`: list, replace and retire the deployment's
//! OpenSearch message index generations. See
//! `docs/opensearch-search-deployment.md` for when to run each.

use anyhow::{Context, Result};
use buzz_db::search_index::{IndexGeneration, IndexState};
use buzz_search::generations::{self, GenerationError, Retired};
use buzz_search::opensearch::{OpenSearchConfig, SearchIndex};
use clap::Subcommand;
use serde_json::json;

#[derive(Debug, Subcommand)]
pub enum SearchIndexCommand {
    /// Print every recorded generation, its state, and for one not yet
    /// retired how many communities its backfill has left.
    List,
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
    /// the cluster answers that it is gone. Refuses the active generation.
    Retire {
        /// The generation to retire.
        #[arg(long)]
        generation: i64,
    },
}

pub async fn run(command: SearchIndexCommand) -> Result<i32> {
    let db = crate::connect_db().await?;
    match command {
        SearchIndexCommand::List => {
            let mut rows = Vec::new();
            let outbox = db.search_outbox_store();
            for generation in db.search_index_store().all().await? {
                let mut row = describe(&generation);
                // Read from Postgres for this generation, unlike the gauge,
                // which follows the active one only once the indexer has
                // seen it.
                row["backfill_remaining"] = if generation.state == IndexState::Retired {
                    serde_json::Value::Null
                } else {
                    outbox
                        .backfill_remaining(generation.generation)
                        .await?
                        .into()
                };
                rows.push(row);
            }
            println!("{}", serde_json::to_string_pretty(&rows)?);
            Ok(0)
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
        SearchIndexCommand::Retire { generation } => {
            let index = search_index()?;
            outcome(
                generations::retire(&db, &index, generation)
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
    })
}
