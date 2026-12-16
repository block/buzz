//! Scenario-driven relay load generator. See `perf/LOADGEN.md`.
//!
//! Usage:
//!   buzz-loadgen seed <scenario.toml>
//!   buzz-loadgen bulk-seed <scenario.toml> [--skip-setup] [--fast-sig] [--output <path>]
//!   buzz-loadgen run <scenario.toml> [--shard i/n] [--report <path>]
//!   buzz-loadgen teardown <scenario.toml>

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;

use buzz_test_client::loadgen::{
    bulk_seed::{self, BulkSeedOptions},
    net::Net,
    run,
    scenario::Scenario,
    seed, stats, teardown,
};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "buzz-loadgen",
    about = "Scenario-driven Buzz relay load generator"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create the scenario's communities, channels, history and deep threads.
    Seed { scenario: PathBuf },
    /// Provision communities/channels via HTTP and stream PostgreSQL `COPY` SQL
    /// for large historical corpora (pipe directly into `psql "$DATABASE_URL"`).
    BulkSeed {
        scenario: PathBuf,
        /// Skip HTTP provisioning of communities, channels, and memberships.
        #[arg(long)]
        skip_setup: bool,
        /// Write SQL to this file instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Rows per `BEGIN ... COPY ... INSERT ... COMMIT` transaction.
        #[arg(long, default_value_t = 50_000)]
        batch_size: usize,
        /// Override `corpus.bulk_seed_span_days` (days back from now).
        #[arg(long)]
        span_days: Option<u32>,
        /// Skip secp256k1 Schnorr signing (real SHA-256 event IDs still computed).
        #[arg(long)]
        fast_sig: bool,
        /// Explicit `communities.id` UUID for single-community relays.
        #[arg(long)]
        community_id: Option<String>,
    },
    /// Drive the simulated population through the scenario's ramp.
    Run {
        scenario: PathBuf,
        /// Run only clients with global index g where g % n == i.
        #[arg(long, default_value = "0/1", value_parser = run::Shard::parse)]
        shard: run::Shard,
        /// Also write the JSON report here.
        #[arg(long)]
        report: Option<PathBuf>,
    },
    /// Archive the scenario's communities and request their deletion.
    Teardown { scenario: PathBuf },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = rustls::crypto::CryptoProvider::install_default(
        rustls::crypto::aws_lc_rs::default_provider(),
    );
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let path = match &cli.command {
        Command::Seed { scenario }
        | Command::BulkSeed { scenario, .. }
        | Command::Run { scenario, .. }
        | Command::Teardown { scenario } => scenario,
    };
    let scenario = Scenario::parse(&std::fs::read_to_string(path)?)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;

    if let Command::BulkSeed {
        skip_setup,
        output,
        batch_size,
        span_days,
        fast_sig,
        community_id,
        ..
    } = cli.command
    {
        if !skip_setup {
            let net = Net::new(&scenario).await?;
            seed::provision_structure(&scenario, &net).await?;
        }
        let opts = BulkSeedOptions {
            batch_size,
            span_days,
            fast_sig,
            community_id,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let summary = match output {
            Some(path) => {
                let file = std::fs::File::create(&path)?;
                let mut writer = BufWriter::with_capacity(256 * 1024, file);
                let summary = bulk_seed::write_copy_sql(&scenario, &opts, &mut writer)?;
                writer.flush()?;
                summary
            }
            None => {
                let stdout = io::stdout();
                let mut writer = BufWriter::with_capacity(256 * 1024, stdout.lock());
                let summary = bulk_seed::write_copy_sql(&scenario, &opts, &mut writer)?;
                writer.flush()?;
                summary
            }
        };
        let elapsed = started.elapsed().as_secs_f64();
        eprintln!(
            "bulk-seed: wrote {} rows across {} batches in {:.2}s ({:.0} rows/s)",
            summary.rows,
            summary.batches,
            elapsed,
            summary.rows as f64 / elapsed.max(1e-6),
        );
        return Ok(());
    }

    let net = Net::new(&scenario).await?;

    match cli.command {
        Command::BulkSeed { .. } => unreachable!("handled above"),
        Command::Seed { .. } => {
            let stats = Arc::new(stats::Stats::default());
            let started = std::time::Instant::now();
            let outcome = seed::seed(&scenario, &net, &stats).await;
            let summary = stats.snapshot();
            let base = stats::Snapshot::default();
            let report = serde_json::json!({
                "run_id": scenario.run_id,
                "ops": stats::ops_json(&summary.since(&base), started.elapsed().as_secs_f64()),
                "failures": summary.reasons_since(&base, 10),
            });
            println!("{report}");
            outcome
        }
        Command::Run { shard, report, .. } => {
            let (outcome, value) = match run::run(scenario, net, shard).await {
                Ok(value) => (Ok(()), value),
                Err(value) => (Err(anyhow::anyhow!("ramp aborted; see report")), value),
            };
            let text = serde_json::to_string_pretty(&value)?;
            println!("{text}");
            if let Some(path) = report {
                std::fs::write(path, text)?;
            }
            outcome
        }
        Command::Teardown { .. } => {
            let report = teardown::teardown(&scenario, &net).await?;
            println!("{}", report.to_json());
            if !report.failures.is_empty() {
                anyhow::bail!(
                    "{} communities failed teardown; re-run to retry",
                    report.failures.len()
                );
            }
            Ok(())
        }
    }
}
