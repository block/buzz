//! `messages compare`: a person's own search on both of the relay's engines,
//! side by side, without saying which is which. Temporary: it goes when the
//! relay has one engine again.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use buzz_core::side_by_side::{age, printable, snippet, wilson};
use nostr::Event;
use serde::{Deserialize, Serialize};

use super::search_filter;
use crate::commands::channels::relay_supports;
use crate::{client::BuzzClient, error::CliError};

const EXTENSION: &str = "buzz-search-backend";

/// Hits to ask each engine for, and how many of them to show.
const FETCHED: u32 = 20;
const SHOWN: usize = 5;

/// A person's choice between the lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Pick {
    Postgres,
    OpenSearch,
    Tie,
}

/// One line of the results file: ids and the shape of the query, never text.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Comparison {
    /// When it was judged, in Unix seconds.
    at: i64,
    mode: String,
    sort: String,
    word_count: usize,
    last_word_len: usize,
    /// The ids shown, best first.
    postgres: Vec<String>,
    opensearch: Vec<String>,
    /// Both lists were the same, so nobody was asked: a tie.
    identical: bool,
    pick: Pick,
}

/// What a results file adds up to.
#[derive(Debug, PartialEq, Serialize)]
struct Summary {
    comparisons: usize,
    postgres: u32,
    opensearch: u32,
    ties: u32,
    /// Ties because the lists were the same.
    identical: u32,
    /// OpenSearch's share of the picks that weren't ties.
    opensearch_win_rate: Option<f64>,
    /// Its 95% Wilson interval.
    interval: Option<[f64; 2]>,
}

/// Search for `query` on both engines, ask which list is better, and add the
/// answer to `file`.
pub(super) async fn compare(
    client: &BuzzClient,
    query: &str,
    file: Option<PathBuf>,
) -> Result<(), CliError> {
    // The lists hold whatever the person can read, direct messages included,
    // so they go to a person's screen, not to a program or a model.
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(CliError::Usage(
            "messages compare asks a person to choose: run it in a terminal".into(),
        ));
    }
    if query.trim().is_empty() {
        return Err(CliError::Usage("the search is empty".into()));
    }
    let path = file.map_or_else(default_file, Ok)?;
    // Before the search, so an answer is never lost to a bad path.
    let mut results = open(&path)?;
    let lists = search_both(client, query).await?;
    let now = nostr::Timestamp::now().as_secs() as i64;
    let mut out = std::io::stdout();
    let judged = judge(
        &mut std::io::stdin().lock(),
        &mut out,
        query,
        &lists,
        rand::random(),
        now,
    )
    .map_err(terminal)?;
    let Some(comparison) = judged else {
        return Ok(());
    };
    let mut line = serde_json::to_string(&comparison)
        .map_err(|e| CliError::Other(format!("cannot write the comparison: {e}")))?;
    line.push('\n');
    results
        .write_all(line.as_bytes())
        .and_then(|()| results.sync_all())
        .map_err(|e| file_error(&path, &e))?;
    writeln!(out, "Saved to {}.", path.display()).map_err(terminal)
}

/// Print what the comparisons in `file` add up to.
pub(super) fn summary(file: Option<PathBuf>) -> Result<(), CliError> {
    let path = file.map_or_else(default_file, Ok)?;
    let text = std::fs::read_to_string(&path).map_err(|e| file_error(&path, &e))?;
    let summary = summarize(&text)?;
    let json = serde_json::to_string(&summary)
        .map_err(|e| CliError::Other(format!("cannot write the summary: {e}")))?;
    println!("{json}");
    Ok(())
}

fn terminal(error: std::io::Error) -> CliError {
    CliError::Other(format!("cannot use the terminal: {error}"))
}

fn file_error(path: &Path, error: &std::io::Error) -> CliError {
    CliError::Other(format!("cannot use {}: {error}", path.display()))
}

fn default_file() -> Result<PathBuf, CliError> {
    dirs::data_dir()
        .map(|dir| dir.join("buzz-cli").join("search-comparisons.jsonl"))
        .ok_or_else(|| CliError::Usage("no data directory here: pass --file".into()))
}

fn open(path: &Path) -> Result<File, CliError> {
    let open = || {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        OpenOptions::new().append(true).create(true).open(path)
    };
    open().map_err(|e| file_error(path, &e))
}

/// What each engine found, best first, with the text each message has now.
struct Lists {
    postgres: Vec<Hit>,
    opensearch: Vec<Hit>,
}

struct Hit {
    id: String,
    created_at: i64,
    text: String,
}

async fn search_both(client: &BuzzClient, query: &str) -> Result<Lists, CliError> {
    if !relay_supports(client, EXTENSION).await? {
        return Err(CliError::Other(format!(
            "this relay does not let a search choose its engine (missing \"{EXTENSION}\" in supported_extensions)"
        )));
    }
    let (postgres, opensearch) = futures_util::try_join!(
        search(client, query, "postgres"),
        search(client, query, "opensearch"),
    )?;
    // Postgres finds a message by the text it was posted with and OpenSearch
    // by its latest edit, so show the latest edit in both.
    let mut ids: Vec<String> = postgres
        .iter()
        .chain(&opensearch)
        .map(|event| event.id.to_hex())
        .collect();
    ids.sort();
    ids.dedup();
    let edits = if ids.is_empty() {
        Vec::new()
    } else {
        events(
            client,
            &serde_json::json!({"kinds": [40003], "#e": ids, "limit": 500}),
        )
        .await?
    };
    let hits = |found: Vec<Event>| {
        found
            .iter()
            .map(|event| Hit {
                id: event.id.to_hex(),
                created_at: event.created_at.as_secs() as i64,
                text: super::edit::latest_edit(event, &edits).content.clone(),
            })
            .collect()
    };
    Ok(Lists {
        postgres: hits(postgres),
        opensearch: hits(opensearch),
    })
}

async fn search(client: &BuzzClient, query: &str, engine: &str) -> Result<Vec<Event>, CliError> {
    let mut filter = search_filter(Some(query), None, None, None, None, Some(FETCHED))?;
    filter["search_backend"] = serde_json::json!(engine);
    let mut found = events(client, &filter).await?;
    found.truncate(SHOWN);
    Ok(found)
}

async fn events(client: &BuzzClient, filter: &serde_json::Value) -> Result<Vec<Event>, CliError> {
    serde_json::from_str(&client.query(filter).await?)
        .map_err(|e| CliError::Other(format!("invalid search response: {e}")))
}

/// Show both lists, Postgres' on top if `postgres_first`, and ask for a pick.
/// `None` when the person stops.
fn judge(
    input: &mut impl BufRead,
    out: &mut impl Write,
    query: &str,
    lists: &Lists,
    postgres_first: bool,
    now: i64,
) -> std::io::Result<Option<Comparison>> {
    let ids = |hits: &[Hit]| hits.iter().map(|hit| hit.id.clone()).collect::<Vec<_>>();
    let (postgres, opensearch) = (ids(&lists.postgres), ids(&lists.opensearch));
    let identical = postgres == opensearch;
    let pick = if identical {
        let same = if postgres.is_empty() {
            "Neither engine found anything."
        } else {
            "Both engines found the same messages in the same order."
        };
        writeln!(out, "{same}")?;
        Some(Pick::Tie)
    } else {
        ask(input, out, query, lists, postgres_first, now)?
    };
    let words: Vec<&str> = query.split_whitespace().collect();
    Ok(pick.map(|pick| Comparison {
        at: now,
        mode: "fulltext".into(),
        sort: "relevance".into(),
        word_count: words.len(),
        last_word_len: words.last().map_or(0, |word| word.chars().count()),
        postgres,
        opensearch,
        identical,
        pick,
    }))
}

fn ask(
    input: &mut impl BufRead,
    out: &mut impl Write,
    query: &str,
    lists: &Lists,
    postgres_first: bool,
    now: i64,
) -> std::io::Result<Option<Pick>> {
    let mut order = [
        (Pick::Postgres, &lists.postgres),
        (Pick::OpenSearch, &lists.opensearch),
    ];
    if !postgres_first {
        order.reverse();
    }
    let [(a, first), (b, second)] = order;
    writeln!(out, "Search: {}", printable(query))?;
    for (name, hits) in [("A", first), ("B", second)] {
        writeln!(out, "\nList {name}")?;
        if hits.is_empty() {
            writeln!(out, "  no results")?;
        }
        for (index, hit) in hits.iter().enumerate() {
            let (age, text) = (age(hit.created_at, now), snippet(&hit.text, query));
            writeln!(out, "  {}. [{age} old] {text}", index + 1)?;
        }
    }
    loop {
        write!(
            out,
            "\nWhich list is better for this search? a, b or t for a tie (q to stop): "
        )?;
        out.flush()?;
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 {
            return Ok(None);
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "a" => return Ok(Some(a)),
            "b" => return Ok(Some(b)),
            "t" => return Ok(Some(Pick::Tie)),
            "q" => return Ok(None),
            _ => {}
        }
    }
}

fn summarize(lines: &str) -> Result<Summary, CliError> {
    let mut comparisons = Vec::new();
    for (index, line) in lines.lines().enumerate() {
        let comparison: Comparison = serde_json::from_str(line)
            .map_err(|e| CliError::Other(format!("line {} of the file: {e}", index + 1)))?;
        comparisons.push(comparison);
    }
    let count = |pick| comparisons.iter().filter(|c| c.pick == pick).count() as u32;
    let (postgres, opensearch) = (count(Pick::Postgres), count(Pick::OpenSearch));
    let win_rate = wilson(opensearch, postgres + opensearch);
    Ok(Summary {
        comparisons: comparisons.len(),
        postgres,
        opensearch,
        ties: count(Pick::Tie),
        identical: comparisons.iter().filter(|c| c.identical).count() as u32,
        opensearch_win_rate: win_rate.map(|(rate, _)| rate),
        interval: win_rate.map(|(_, interval)| interval),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::routing::{get, post};
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use serde_json::{json, Value};

    use super::*;

    fn hit(id: &str, text: &str) -> Hit {
        Hit {
            id: id.into(),
            created_at: 0,
            text: text.into(),
        }
    }

    fn lists() -> Lists {
        Lists {
            postgres: vec![hit("01", "marmalade one"), hit("02", "two")],
            opensearch: vec![hit("02", "two"), hit("03", "three\x1b[2J")],
        }
    }

    fn answer(lists: &Lists, typed: &str, postgres_first: bool) -> (Option<Comparison>, String) {
        let mut out = Vec::new();
        let query = "orange Marmalade";
        let judged = judge(
            &mut typed.as_bytes(),
            &mut out,
            query,
            lists,
            postgres_first,
            3 * 86_400,
        );
        (judged.unwrap(), String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_lists_are_unlabelled_and_the_saved_line_has_no_text() {
        for (typed, postgres_first, pick) in [
            ("a\n", true, Pick::Postgres),
            ("B\n", true, Pick::OpenSearch),
            ("a\n", false, Pick::OpenSearch),
            ("both\nb\n", false, Pick::Postgres),
            ("t\n", true, Pick::Tie),
        ] {
            let (comparison, out) = answer(&lists(), typed, postgres_first);
            let comparison = comparison.unwrap();
            assert_eq!(comparison.pick, pick, "{typed:?} {postgres_first}");
            let shown = out.to_lowercase();
            assert!(!shown.contains("postgres") && !shown.contains("opensearch"));
            assert!(out.contains("1. [3 days old] marmalade one"), "{out}");
            assert!(!out.contains('\x1b'), "a message can't drive the terminal");
            assert_eq!(
                serde_json::to_value(&comparison).unwrap(),
                json!({
                    "at": 259_200, "mode": "fulltext", "sort": "relevance",
                    "word_count": 2, "last_word_len": 9,
                    "postgres": ["01", "02"], "opensearch": ["02", "03"],
                    "identical": false, "pick": pick,
                })
            );
        }
        for stopped in ["q\n", "", "what\n"] {
            assert_eq!(answer(&lists(), stopped, true).0, None);
        }
    }

    #[test]
    fn equal_lists_are_a_tie_nobody_is_asked_about() {
        let mut same = lists();
        same.opensearch = vec![hit("01", "marmalade one"), hit("02", "two")];
        let comparison = answer(&same, "", true).0.unwrap();
        assert!(comparison.identical);
        assert_eq!(comparison.pick, Pick::Tie);

        same.postgres.clear();
        same.opensearch.clear();
        let (comparison, out) = answer(&same, "", true);
        assert_eq!(comparison.unwrap().pick, Pick::Tie);
        assert!(out.contains("Neither"), "{out}");
    }

    #[test]
    fn the_summary_leaves_ties_out_of_the_win_rate() {
        let line = |typed: &str| {
            let comparison = answer(&lists(), typed, true).0.unwrap();
            serde_json::to_string(&comparison).unwrap() + "\n"
        };
        let file = line("a\n") + &line("b\n").repeat(3) + &line("t\n");
        let summary = summarize(&file).unwrap();
        assert_eq!((summary.comparisons, summary.ties), (5, 1));
        assert_eq!((summary.postgres, summary.opensearch), (1, 3));
        assert_eq!(summary.opensearch_win_rate, Some(0.75));
        assert_eq!(summary.interval, wilson(3, 4).map(|(_, interval)| interval));
        assert_eq!(summarize("").unwrap().opensearch_win_rate, None);
        let error = summarize(&(line("a\n") + "{}\n")).unwrap_err().to_string();
        assert!(error.starts_with("line 2"), "{error}");
    }

    /// A relay whose engines answer with different lists, and what it was
    /// asked.
    struct Relay {
        extensions: Value,
        postgres: Vec<Event>,
        opensearch: Vec<Event>,
        edits: Vec<Event>,
        asked: Mutex<Vec<Value>>,
    }

    async fn serve(relay: Relay) -> (BuzzClient, Arc<Relay>) {
        let relay = Arc::new(relay);
        let app = axum::Router::new()
            .route(
                "/info",
                get(|State(relay): State<Arc<Relay>>| async move {
                    json!({"supported_extensions": relay.extensions}).to_string()
                }),
            )
            .route(
                "/query",
                post(|State(relay): State<Arc<Relay>>, body: String| async move {
                    let filters: Vec<Value> = serde_json::from_str(&body).unwrap();
                    let found = match filters[0]["search_backend"].as_str() {
                        Some("postgres") => &relay.postgres,
                        Some("opensearch") => &relay.opensearch,
                        _ => &relay.edits,
                    };
                    relay.asked.lock().unwrap().extend(filters);
                    serde_json::to_string(found).unwrap()
                }),
            )
            .with_state(Arc::clone(&relay));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let credentials = crate::credentials::Credentials::from_keys(Keys::generate());
        (BuzzClient::new(url, credentials).unwrap(), relay)
    }

    #[tokio::test]
    async fn each_engine_is_asked_by_name_and_edits_are_shown() {
        let keys = Keys::generate();
        let channel = uuid::Uuid::new_v4().to_string();
        let event = |kind, text: &str, edited: Option<&Event>| {
            let mut tags = vec![Tag::parse(["h", &channel]).unwrap()];
            tags.extend(edited.map(|event| Tag::parse(["e", &event.id.to_hex()]).unwrap()));
            EventBuilder::new(Kind::Custom(kind), text)
                .tags(tags)
                .sign_with_keys(&keys)
                .unwrap()
        };
        let found: Vec<Event> = (0..7)
            .map(|n| event(9, &format!("jam {n}"), None))
            .collect();
        let edit = event(40003, "marmalade", Some(&found[6]));
        let relay = |extensions| Relay {
            extensions,
            postgres: found.clone(),
            opensearch: vec![found[6].clone()],
            edits: vec![edit.clone()],
            asked: Mutex::default(),
        };

        let (client, asked) = serve(relay(json!([EXTENSION]))).await;
        let lists = search_both(&client, "jam").await.unwrap();
        let texts = |hits: &[Hit]| hits.iter().map(|h| h.text.clone()).collect::<Vec<_>>();
        assert_eq!(
            texts(&lists.postgres),
            ["jam 0", "jam 1", "jam 2", "jam 3", "jam 4"]
        );
        assert_eq!(texts(&lists.opensearch), ["marmalade"]);
        let filters = std::mem::take(&mut *asked.asked.lock().unwrap());
        let mut engines: Vec<_> = filters
            .iter()
            .map(|filter| filter["search_backend"].as_str())
            .collect();
        engines.sort();
        assert_eq!(engines, [None, Some("opensearch"), Some("postgres")]);

        // An older relay ignores `search_backend`, and would compare its one
        // engine with itself.
        let (client, asked) = serve(relay(json!([]))).await;
        assert!(search_both(&client, "jam").await.is_err());
        assert!(asked.asked.lock().unwrap().is_empty());
    }
}
