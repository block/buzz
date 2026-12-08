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
    /// Print every recorded generation, its state, and for a `building` or
    /// `active` one how many communities its backfill has left.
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
                // Read from Postgres for this generation, unlike the gauge,
                // which follows the active one only once the indexer has
                // seen it. Retiring and retired generations are never
                // backfilled again, so report null rather than querying
                // search_backfill (which would otherwise count communities
                // already on a newer generation).
                let outbox = &outbox;
                let row = describe_for_list(&generation, |gen_id| async move {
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

async fn describe_for_list<F, Fut>(
    generation: &IndexGeneration,
    backfill_remaining: F,
) -> Result<serde_json::Value>
where
    F: FnOnce(i64) -> Fut,
    Fut: std::future::Future<Output = Result<u64>>,
{
    let mut row = describe(generation);
    row["backfill_remaining"] = match generation.state {
        IndexState::Building | IndexState::Active => {
            backfill_remaining(generation.generation).await?.into()
        }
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
        }
    }

    #[tokio::test]
    async fn list_row_queries_backfill_remaining_for_building_and_active() {
        for (gen_id, state, remaining) in [
            (2, IndexState::Building, 5_u64),
            (3, IndexState::Active, 1_u64),
        ] {
            let generation = sample_generation(gen_id, state);
            let mut queried = None;
            let row = describe_for_list(&generation, |id| {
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
    async fn list_row_returns_null_without_querying_for_retiring_and_retired() {
        for (gen_id, state) in [(1, IndexState::Retiring), (0, IndexState::Retired)] {
            let generation = sample_generation(gen_id, state);
            let row = describe_for_list(&generation, |id| async move {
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
        let err = describe_for_list(&generation, |_| async {
            Err(anyhow::anyhow!("db unavailable"))
        })
        .await
        .expect_err("error must propagate");

        assert!(err.to_string().contains("db unavailable"));
    }
}
