//! `buzz-admin search-eval`: measure search quality with searches whose
//! right answer is known. See `docs/search-eval.md` for how to run it and
//! read its reports.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use buzz_core::CommunityId;
use buzz_db::{Db, DbConfig, Scope, SearchStore};
use buzz_search::eval::{
    Engine, Evaluator, InvariantOptions, ProbeOptions, ProbeReport, ProbeSource, DEFAULT_MIN_AGE,
};
use buzz_search::SearchService;
use clap::{Args, Subcommand};

#[derive(Debug, Subcommand)]
pub enum SearchEvalCommand {
    /// Search for known messages and print, as JSON, where each engine ranks
    /// them. The report holds ids, ranks and scores, and no text.
    Probe {
        #[command(flatten)]
        target: Target,
        /// Most probes to run, shared evenly between the query shapes.
        #[arg(long, default_value_t = 450)]
        probes: usize,
        /// Messages to count how rare each word is over.
        #[arg(long, default_value_t = 5_000)]
        corpus: usize,
        /// Run the probes of this saved report again instead of drawing new
        /// ones.
        #[arg(long, conflicts_with_all = ["probes", "corpus"])]
        report: Option<PathBuf>,
    },
    /// Check rules any sound engine follows, on the canary messages and on
    /// live ones, and print the result as JSON. A broken rule is in the
    /// report and does not change the exit code. A run that had to stop early
    /// prints what it checked until then, and exits with 1.
    Invariants {
        #[command(flatten)]
        target: Target,
        /// Live messages to check each rule on.
        #[arg(long, default_value_t = 50)]
        messages: usize,
    },
}

/// What to evaluate, and how messages are drawn.
#[derive(Debug, Args)]
pub struct Target {
    /// Host of the community to search. Without it, the community of
    /// `RELAY_URL`.
    #[arg(long)]
    host: Option<String>,
    /// Run on Postgres alone. OpenSearch is not contacted, and doesn't have
    /// to be configured.
    #[arg(long)]
    postgres_only: bool,
    /// The relay's public key in hex. Its own messages count as an agent's.
    /// Without it, the key of `BUZZ_RELAY_PRIVATE_KEY`.
    #[arg(long)]
    relay_pubkey: Option<String>,
    /// Decides which messages are drawn. Without it, a new one, which the
    /// report names. To run the same probes again, use `--report`: times are
    /// drawn up to now, so a seed alone doesn't repeat a run.
    #[arg(long)]
    seed: Option<u64>,
    /// Age in seconds of the youngest message used. Messages younger than
    /// OpenSearch's indexing delay would count against it.
    #[arg(long, default_value_t = DEFAULT_MIN_AGE.as_secs())]
    min_age_secs: u64,
}

impl Target {
    fn engines(&self) -> &'static [Engine] {
        if self.postgres_only {
            &[Engine::Postgres]
        } else {
            &[Engine::Postgres, Engine::OpenSearch]
        }
    }

    fn relay(&self) -> Result<[u8; 32]> {
        if let Some(hex) = &self.relay_pubkey {
            let key = nostr::PublicKey::from_hex(hex).context("invalid --relay-pubkey")?;
            return Ok(key.to_bytes());
        }
        let key = std::env::var("BUZZ_RELAY_PRIVATE_KEY")
            .context("pass --relay-pubkey or set BUZZ_RELAY_PRIVATE_KEY")?;
        // The parse error could quote the key.
        let keys = nostr::Keys::parse(&key)
            .map_err(|_| anyhow::anyhow!("BUZZ_RELAY_PRIVATE_KEY is not a valid key"))?;
        Ok(keys.public_key().to_bytes())
    }
}

/// The connections one evaluation runs on.
struct Setup {
    db: Db,
    service: SearchService,
    community: CommunityId,
    relay: [u8; 32],
    now: i64,
    seed: u64,
}

impl Setup {
    async fn new(target: &Target) -> Result<Self> {
        let relay = target.relay()?;
        // Searches read the replica when the relay's do.
        let config = DbConfig {
            read_database_url: std::env::var("READ_DATABASE_URL")
                .ok()
                .filter(|url| !url.trim().is_empty()),
            ..crate::db_config_from_env()
        };
        let db = Db::new(&config).await?;
        let community = match &target.host {
            Some(host) => {
                db.lookup_community_by_host(Scope::Fleet, host)
                    .await?
                    .with_context(|| format!("no community has the host {host}"))?
                    .id
            }
            None => crate::resolve_admin_tenant(&db).await?.community(),
        };
        let store = SearchStore::connect(&config)?;
        let service = if target.postgres_only {
            SearchService::new(store)
        } else {
            SearchService::with_opensearch(store, crate::search_index::search_index()?)
                .with_index_registry(db.search_index_store())
        };
        let now = chrono::Utc::now().timestamp();
        Ok(Self {
            db,
            service,
            community,
            relay,
            now,
            // Seconds stay exact in every JSON reader, unlike a full u64.
            seed: target.seed.unwrap_or(now.unsigned_abs()),
        })
    }

    fn evaluator(&self) -> Evaluator<'_> {
        Evaluator {
            service: &self.service,
            db: &self.db,
            community: self.community,
            relay: self.relay,
        }
    }
}

pub async fn run(command: SearchEvalCommand) -> Result<i32> {
    match command {
        SearchEvalCommand::Probe {
            target,
            probes,
            corpus,
            report,
        } => {
            let source = match report {
                Some(path) => ProbeSource::Saved(Box::new(read_probe_report(&path)?)),
                None => ProbeSource::Sample,
            };
            let setup = Setup::new(&target).await?;
            let options = ProbeOptions {
                probes,
                corpus,
                min_age: Duration::from_secs(target.min_age_secs),
                ..ProbeOptions::new(setup.seed, setup.now)
            };
            let report = setup
                .evaluator()
                .probe(target.engines(), source, &options)
                .await?;
            if let Some(warning) = no_scores(&report) {
                eprintln!("{warning}");
            }
            print(&report)
        }
        SearchEvalCommand::Invariants { target, messages } => {
            let setup = Setup::new(&target).await?;
            let options = InvariantOptions {
                messages,
                min_age: Duration::from_secs(target.min_age_secs),
                ..InvariantOptions::new(setup.seed, setup.now)
            };
            let report = setup
                .evaluator()
                .invariants(target.engines(), &options)
                .await?;
            print(&report)?;
            Ok(match &report.stopped {
                Some(reason) => {
                    eprintln!("the run stopped early: {reason}");
                    1
                }
                None => 0,
            })
        }
    }
}

fn read_probe_report(path: &std::path::Path) -> Result<ProbeReport> {
    let json =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    ProbeReport::from_json(&json).with_context(|| format!("cannot use {}", path.display()))
}

/// What to say of a report without scores, whose means are all empty.
fn no_scores(report: &ProbeReport) -> Option<String> {
    report.results.is_empty().then(|| {
        format!(
            "warning: no probe was scored, so this report says nothing about search quality \
             (messages sampled: {})",
            report.corpus
        )
    })
}

fn print(report: &impl serde::Serialize) -> Result<i32> {
    println!("{}", serde_json::to_string_pretty(report)?);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(subcommand)]
        command: SearchEvalCommand,
    }

    fn probe(args: &[&str]) -> Target {
        let args = ["test", "probe"].iter().chain(args);
        match Cli::try_parse_from(args).expect("arguments").command {
            SearchEvalCommand::Probe { target, .. } => target,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn postgres_only_never_names_opensearch() {
        assert_eq!(probe(&["--postgres-only"]).engines(), [Engine::Postgres]);
        assert_eq!(probe(&[]).engines(), [Engine::Postgres, Engine::OpenSearch]);
    }

    #[test]
    fn a_saved_report_replaces_the_sample() {
        let args = ["test", "probe", "--report", "a.json", "--probes", "9"];
        assert!(Cli::try_parse_from(args).is_err());
    }

    #[test]
    fn a_report_without_scores_says_so() {
        let mean = serde_json::json!({ "shapes": [], "engines": {}, "paired": null });
        let mut report = serde_json::json!({
            "version": buzz_search::eval::REPORT_VERSION,
            "community": uuid::Uuid::nil(),
            "started_at": 0,
            "seed": 0,
            "engines": ["postgres"],
            "index": null,
            "corpus": 0,
            "dropped": { "unreadable": 0, "edited": 0, "unfit": 0 },
            "failed": [],
            "gated_mean": mean,
            "gated_mean_with_url": mean,
            "full_mean": mean,
            "shapes": [],
            "agent_share": {},
            "results": [],
        });
        let read = |report: &serde_json::Value| {
            ProbeReport::from_json(&report.to_string()).expect("report")
        };
        assert!(no_scores(&read(&report)).is_some());
        report["results"] = serde_json::json!([{
            "event_id": "00".repeat(32),
            "created_at": 0,
            "shape": "rare2",
            "selector": { "words": [0, 1] },
            "seed": 0,
            "author": "person",
            "age": "week",
            "ranks": {},
        }]);
        assert!(no_scores(&read(&report)).is_none());
    }

    #[test]
    fn the_relay_key_is_read_as_a_public_key() {
        let keys = nostr::Keys::generate();
        let hex = keys.public_key().to_hex();
        let target = probe(&["--relay-pubkey", &hex]);
        assert_eq!(target.relay().unwrap(), keys.public_key().to_bytes());
        assert!(probe(&["--relay-pubkey", "nope"]).relay().is_err());
    }
}
