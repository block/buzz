//! `buzz-admin search-eval`: measure search quality with searches whose
//! right answer is known. See `docs/search-eval.md` for how to run it and
//! read its reports.

mod judge;

use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use buzz_core::CommunityId;
use buzz_db::{Db, DbConfig, Scope, SearchStore};
use buzz_search::eval::{
    too_few_for_a_baseline, Comparison, Engine, EvalError, Evaluator, GateInput, GateReport,
    InvariantOptions, InvariantReport, Judgments, ProbeOptions, ProbeReport, ProbeSource, Shape,
    Thresholds, DEFAULT_MIN_AGE,
};
use buzz_search::SearchService;
use clap::{Args, Subcommand};

#[derive(Debug, Subcommand)]
pub enum SearchEvalCommand {
    /// Search for known messages and print, as JSON, where each engine ranks
    /// them. The report holds ids, ranks and scores, and no text.
    Probe {
        #[command(flatten)]
        draw: Draw,
        /// Most probes to run, shared evenly between the query shapes. The
        /// baseline of the verdict needs more: see `docs/search-eval.md`.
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
        draw: Draw,
        /// Live messages to check each rule on.
        #[arg(long, default_value_t = 50)]
        messages: usize,
    },
    /// Judge both engines' first hits for the queries of a probe report,
    /// without knowing which list is whose. The judgments are saved after each
    /// answer, and running this again goes on where it stopped. At the end it
    /// prints the result as JSON. It needs a terminal: the lists are for a
    /// person to read.
    SideBySide {
        /// A report of `probe` on both engines.
        report: PathBuf,
        /// The file to keep the judgments in. It holds ids, grades and picks,
        /// and no text.
        #[arg(long)]
        judgments: PathBuf,
        /// Comparisons to judge in all. Fixed when the file is made, because
        /// judging until the result pleases would make a win likelier than it
        /// is.
        #[arg(long)]
        comparisons: Option<usize>,
        /// Query shapes to judge, in equal parts. Without it, all but
        /// `partial` and `partial1`. `rare2`, `rare3`, `prefix2`, `prefix3`
        /// and `url` must be among them: the verdict counts their picks, and
        /// no others. Fixed when the file is made.
        #[arg(long, value_delimiter = ',', value_parser = shape)]
        shapes: Vec<Shape>,
        #[command(flatten)]
        target: Target,
    },
    /// Print, as JSON, how each engine's ranks changed between two probe
    /// reports, over the searches in both.
    Compare {
        /// The earlier report.
        before: PathBuf,
        /// The later report.
        after: PathBuf,
    },
    /// Print, as JSON, whether saved reports and judgments show that
    /// OpenSearch's results are good enough to move searches to it.
    ///
    /// `pass` covers relevance only. `not_checked` in the output lists what
    /// else a switch needs, such as speed and messages missing from the
    /// index. The verdict doesn't change the exit code.
    Gate(Box<GateArgs>),
}

/// What relevance is judged on. Whatever is left out makes the gates that
/// need it inconclusive.
#[derive(Debug, Args)]
pub struct GateArgs {
    /// The Postgres report the margins were fixed from.
    #[arg(long)]
    baseline: Option<PathBuf>,
    /// The daily probe reports on both engines.
    #[arg(long, num_args = 1..)]
    probes: Vec<PathBuf>,
    /// The invariants reports.
    #[arg(long, num_args = 1..)]
    invariants: Vec<PathBuf>,
    /// The judgments of `side-by-side`.
    #[arg(long)]
    judgments: Option<PathBuf>,
    /// Least improvement in mean reciprocal rank that is a clear win, from 0
    /// to 1.
    #[arg(long)]
    margin_mrr: Option<f64>,
    /// Least improvement in the share of messages ranked in the first three.
    #[arg(long)]
    margin_top3: Option<f64>,
    /// Least improvement in the share of messages in the first 60 hits.
    #[arg(long)]
    margin_recall60: Option<f64>,
    /// How much worse OpenSearch may look on a shape before it counts as
    /// worse, to allow for noise.
    #[arg(long)]
    tolerance: Option<f64>,
    /// Shapes OpenSearch must win on: any of `rare2`, `rare3`, `prefix2` and
    /// `prefix3`. Fix them with the margins.
    #[arg(
        long,
        value_delimiter = ',',
        value_parser = shape,
        default_value = "rare2,rare3,prefix2,prefix3"
    )]
    clear_win_shapes: Vec<Shape>,
    /// Someone has explained every live failure of a rule on OpenSearch.
    #[arg(long)]
    live_failures_explained: bool,
}

/// What to evaluate.
#[derive(Debug, Args)]
pub struct Target {
    /// Host of the community to search. Without it, the community of
    /// `RELAY_URL`.
    #[arg(long)]
    host: Option<String>,
    /// The relay's public key in hex. Its own messages count as an agent's.
    /// Without it, the key of `BUZZ_RELAY_PRIVATE_KEY`.
    #[arg(long)]
    relay_pubkey: Option<String>,
    /// Decides what is drawn at random. Without it, a new one, which the
    /// report names. To run the same probes again, use `probe --report`:
    /// times are drawn up to now, so a seed alone doesn't repeat a run.
    #[arg(long)]
    seed: Option<u64>,
}

/// Which engines to evaluate, and how messages are drawn.
#[derive(Debug, Args)]
pub struct Draw {
    #[command(flatten)]
    target: Target,
    /// Run on Postgres alone. OpenSearch is not contacted, and doesn't have
    /// to be configured.
    #[arg(long)]
    postgres_only: bool,
    /// Age in seconds of the youngest message used. Messages younger than
    /// OpenSearch's indexing delay would count against it.
    #[arg(long, default_value_t = DEFAULT_MIN_AGE.as_secs())]
    min_age_secs: u64,
}

impl Draw {
    fn engines(&self) -> &'static [Engine] {
        if self.postgres_only {
            &[Engine::Postgres]
        } else {
            &[Engine::Postgres, Engine::OpenSearch]
        }
    }
}

impl Target {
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
    async fn new(target: &Target, engines: &[Engine]) -> Result<Self> {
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
        let service = if engines.contains(&Engine::OpenSearch) {
            SearchService::with_opensearch(store, crate::search_index::search_index()?)
                .with_index_registry(db.search_index_store())
        } else {
            SearchService::new(store)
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
            draw,
            probes,
            corpus,
            report,
        } => {
            let source = match report {
                Some(path) => ProbeSource::Saved(Box::new(read(&path, ProbeReport::from_json)?)),
                None => ProbeSource::Sample,
            };
            let setup = Setup::new(&draw.target, draw.engines()).await?;
            let options = ProbeOptions {
                probes,
                corpus,
                min_age: Duration::from_secs(draw.min_age_secs),
                ..ProbeOptions::new(setup.seed, setup.now)
            };
            let report = setup
                .evaluator()
                .probe(draw.engines(), source, &options)
                .await?;
            if let Some(warning) = warning(&report) {
                eprintln!("{warning}");
            }
            print(&report)
        }
        SearchEvalCommand::Invariants { draw, messages } => {
            let setup = Setup::new(&draw.target, draw.engines()).await?;
            let options = InvariantOptions {
                messages,
                min_age: Duration::from_secs(draw.min_age_secs),
                ..InvariantOptions::new(setup.seed, setup.now)
            };
            let report = setup
                .evaluator()
                .invariants(draw.engines(), &options)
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
        SearchEvalCommand::SideBySide {
            report,
            judgments,
            comparisons,
            shapes,
            target,
        } => {
            // Not into a file or a program, which would keep the text.
            if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
                anyhow::bail!("side-by-side asks a person to judge: run it in a terminal");
            }
            let report = read(&report, ProbeReport::from_json)?;
            let setup = Setup::new(&target, &[Engine::Postgres, Engine::OpenSearch]).await?;
            let mut session = match judge::read(&judgments)? {
                Some(session) => {
                    fixed("--comparisons", comparisons, session.comparisons)?;
                    fixed("--seed", target.seed, session.seed)?;
                    let given: BTreeSet<_> = shapes.iter().collect();
                    if !given.is_empty() && given != session.shapes.iter().collect() {
                        anyhow::bail!("--shapes was fixed when the judgments file was made");
                    }
                    session
                }
                None => {
                    let comparisons = comparisons
                        .context("pass --comparisons: how many to judge is fixed at the start")?;
                    let shapes = match shapes.as_slice() {
                        [] => Judgments::default_shapes(),
                        shapes => shapes,
                    };
                    Judgments::new(&report, shapes, comparisons, setup.seed)?
                }
            };
            if judge_all(&setup, &report, &mut session, &judgments).await? {
                print(&session.summary())
            } else {
                // A judge who knows who leads may lean one way in the rest.
                eprintln!(
                    "\nStopped at {} of {}. Run the same command to go on: the judgments are in {}.",
                    session.judged.len(),
                    session.comparisons,
                    judgments.display()
                );
                Ok(0)
            }
        }
        SearchEvalCommand::Compare { before, after } => print(&Comparison::new(
            &read(&before, ProbeReport::from_json)?,
            &read(&after, ProbeReport::from_json)?,
        )?),
        SearchEvalCommand::Gate(args) => print(&gate(&args)?),
    }
}

/// Refuse a new value of an option that `session` already fixed.
fn fixed<T: PartialEq + std::fmt::Display>(name: &str, given: Option<T>, value: T) -> Result<()> {
    match given {
        Some(given) if given != value => {
            anyhow::bail!("{name} was fixed at {value} when the judgments file was made")
        }
        _ => Ok(()),
    }
}

/// Ask about comparisons until `session` is complete, the report runs out or
/// the judge stops, which returns `false`. Talks on stderr, so stdout holds
/// the result alone.
async fn judge_all(
    setup: &Setup,
    report: &ProbeReport,
    session: &mut Judgments,
    path: &Path,
) -> Result<bool> {
    let evaluator = setup.evaluator();
    loop {
        let next = evaluator.next_side_by_side(report, session).await;
        // A new session that failed at once, such as on the wrong community,
        // leaves no file to delete before the next try.
        if next.is_ok() || !session.judged.is_empty() || !session.skipped.is_empty() {
            judge::save(path, session)?;
        }
        let Some((probe, shown)) = next? else {
            if !session.complete() {
                eprintln!(
                    "\nThe report has no more probes. {} of {} comparisons are judged.",
                    session.judged.len(),
                    session.comparisons
                );
            }
            return Ok(true);
        };
        eprintln!(
            "\n--- {} of {} ---",
            session.judged.len() + 1,
            session.comparisons
        );
        let answer = judge::ask(
            &mut std::io::stdin().lock(),
            &mut std::io::stderr(),
            &shown,
            session.first_engine(&probe),
            setup.now,
        )?;
        let Some(answer) = answer else {
            return Ok(false);
        };
        session
            .judged
            .push(shown.judged(probe, answer.pick, answer.grades));
        judge::save(path, session)?;
    }
}

fn gate(args: &GateArgs) -> Result<GateReport> {
    let probes = |paths: &[PathBuf]| -> Result<Vec<_>> {
        let read = |path: &PathBuf| read(path, ProbeReport::from_json);
        paths.iter().map(read).collect()
    };
    let baseline = probes(args.baseline.as_slice())?;
    let invariants: Result<Vec<_>> = args
        .invariants
        .iter()
        .map(|path| read(path, InvariantReport::from_json))
        .collect();
    let judgments = match &args.judgments {
        Some(path) => Some(read(path, Judgments::from_json)?),
        None => None,
    };
    Ok(GateReport::new(&GateInput {
        baseline: baseline.first(),
        probes: &probes(&args.probes)?,
        invariants: &invariants?,
        judgments: judgments.as_ref(),
        thresholds: Thresholds {
            margin_mrr: args.margin_mrr,
            margin_top3: args.margin_top3,
            margin_recall60: args.margin_recall60,
            tolerance: args.tolerance,
        },
        clear_win_shapes: &args.clear_win_shapes,
        live_failures_explained: args.live_failures_explained,
    })?)
}

/// Read a saved report.
fn read<T>(path: &Path, parse: impl Fn(&str) -> Result<T, EvalError>) -> Result<T> {
    let json =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    parse(&json).with_context(|| format!("cannot use {}", path.display()))
}

/// Parse the name of a query shape.
fn shape(name: &str) -> Result<Shape, String> {
    let mut shapes = Shape::ALL.into_iter();
    shapes.find(|shape| shape.label() == name).ok_or_else(|| {
        let names = Shape::ALL.map(Shape::label).join(", ");
        format!("not one of {names}")
    })
}

/// What to say of a report without scores, whose means are all empty, or of
/// a Postgres report too small to be a verdict's baseline.
fn warning(report: &ProbeReport) -> Option<String> {
    if report.results.is_empty() {
        return Some(format!(
            "warning: no probe was scored, so this report says nothing about search quality \
             (messages sampled: {})",
            report.corpus
        ));
    }
    let too_few = too_few_for_a_baseline(report);
    (!too_few.is_empty()).then(|| {
        format!(
            "warning: this report is too small to be the baseline of a verdict. Ask for more \
             with --probes, which all shapes share:\n- {}",
            too_few.join("\n- ")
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

    fn probe(args: &[&str]) -> Draw {
        let args = ["test", "probe"].iter().chain(args);
        match Cli::try_parse_from(args).expect("arguments").command {
            SearchEvalCommand::Probe { draw, .. } => draw,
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
        let none = warning(&read(&report)).unwrap();
        assert!(none.contains("no probe was scored"), "{none}");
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
        // One message of one shape, on Postgres alone.
        let small = warning(&read(&report)).unwrap();
        assert!(small.contains("rare2: 1 of the 100 needed"), "{small}");
        assert!(small.contains("prefix3: 0 of the 100"), "{small}");
        report["engines"] = serde_json::json!(["postgres", "opensearch"]);
        assert_eq!(warning(&read(&report)), None);
    }

    #[test]
    fn the_relay_key_is_read_as_a_public_key() {
        let keys = nostr::Keys::generate();
        let hex = keys.public_key().to_hex();
        let target = probe(&["--relay-pubkey", &hex]).target;
        assert_eq!(target.relay().unwrap(), keys.public_key().to_bytes());
        let nope = probe(&["--relay-pubkey", "nope"]).target;
        assert!(nope.relay().is_err());
    }

    fn gate_args(args: &[&str]) -> Result<GateArgs, clap::Error> {
        let args = ["test", "gate"].iter().chain(args);
        match Cli::try_parse_from(args)?.command {
            SearchEvalCommand::Gate(args) => Ok(*args),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_margin_or_tolerance_is_invented() {
        let args = gate_args(&["--probes", "a.json", "b.json"]).unwrap();
        assert_eq!(args.probes.len(), 2);
        let given = [
            args.margin_mrr,
            args.margin_top3,
            args.margin_recall60,
            args.tolerance,
        ];
        assert_eq!(given, [None; 4]);
        assert_eq!(
            args.clear_win_shapes,
            GateInput::default_clear_win_shapes().to_vec()
        );
        let given = gate_args(&["--clear-win-shapes", "rare2,prefix2"]).unwrap();
        assert_eq!(given.clear_win_shapes, [Shape::Rare2, Shape::Prefix2]);
        assert!(gate_args(&["--clear-win-shapes", "rare9"]).is_err());
    }

    #[test]
    fn what_a_session_fixed_cannot_be_changed() {
        assert!(fixed("--comparisons", None, 40).is_ok());
        assert!(fixed("--comparisons", Some(40), 40).is_ok());
        assert!(fixed("--comparisons", Some(60), 40).is_err());
    }
}
