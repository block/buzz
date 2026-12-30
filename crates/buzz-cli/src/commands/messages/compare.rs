//! `messages compare`: a person's own search on both of the relay's engines,
//! side by side, without saying which is which. Temporary: it goes when the
//! relay has one engine again.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use buzz_core::side_by_side::{age, printable, snippet, wilson};
use futures_util::{StreamExt, TryStreamExt};
use nostr::{Event, EventId};
use serde::{Deserialize, Serialize};

use super::{channel_id_from_event, search_filter};
use crate::commands::channels::relay_supports;
use crate::{client::BuzzClient, error::CliError, SearchModeArg};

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

/// What the comparisons made in one mode add up to.
#[derive(Debug, PartialEq, Serialize)]
struct Summary {
    mode: String,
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
    mode: Option<SearchModeArg>,
    file: Option<PathBuf>,
) -> Result<(), CliError> {
    // The lists hold whatever the person can read, direct messages included,
    // and are for them to judge, not for a program or a model.
    if client.credentials().is_agent() {
        return Err(CliError::Usage(
            "messages compare asks a person to choose: these are an agent's credentials".into(),
        ));
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(CliError::Usage(
            "messages compare asks a person to choose: run it in a terminal".into(),
        ));
    }
    if query.trim().is_empty() {
        return Err(CliError::Usage("the search is empty".into()));
    }
    let path = file.map_or_else(|| default_file(client), Ok)?;
    // Before the search, so an answer is never lost to a bad path.
    let mut results = open(&path)?;
    let mut out = std::io::stdout();
    let (mut input, first) = (std::io::BufReader::new(std::io::stdin()), rand::random());
    let judged = search_and_judge(client, query, mode, &mut input, &mut out, first).await?;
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

/// Search on both engines and ask for a pick, in `mode` or as the app does.
/// `None` when the person stops.
async fn search_and_judge(
    client: &BuzzClient,
    query: &str,
    mode: Option<SearchModeArg>,
    input: &mut impl BufRead,
    out: &mut impl Write,
    postgres_first: bool,
) -> Result<Option<Comparison>, CliError> {
    let mode = mode.unwrap_or(SearchModeArg::Prefix);
    let lists = search_both(client, query, mode).await?;
    let now = nostr::Timestamp::now().as_secs() as i64;
    judge(input, out, query, mode, &lists, postgres_first, now).map_err(terminal)
}

/// Print what the comparisons in `file` add up to in each mode, or in `mode`
/// alone.
pub(super) fn summary(
    client: &BuzzClient,
    mode: Option<SearchModeArg>,
    file: Option<PathBuf>,
) -> Result<(), CliError> {
    let path = file.map_or_else(|| default_file(client), Ok)?;
    let text = std::fs::read_to_string(&path).map_err(|e| file_error(&path, &e))?;
    let summaries = summarize(&text, mode)?;
    let json = serde_json::to_string(&summaries)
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

/// One file for each relay and account, so a win rate never mixes them.
fn default_file(client: &BuzzClient) -> Result<PathBuf, CliError> {
    let relay = client.relay_url();
    let host = relay.split_once("://").map_or(relay, |(_, host)| host);
    let host = host.replace(
        |c: char| !c.is_ascii_alphanumeric() && !".-".contains(c),
        "_",
    );
    let account = &client.public_key().to_hex()[..16];
    dirs::data_dir()
        .map(|dir| {
            dir.join("buzz-cli")
                .join("search-comparisons")
                .join(format!("{host}-{account}.jsonl"))
        })
        .ok_or_else(|| CliError::Usage("no data directory here: pass --file".into()))
}

fn open(path: &Path) -> Result<File, CliError> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    path.parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| options.open(path))
        .map_err(|e| file_error(path, &e))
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

async fn search_both(
    client: &BuzzClient,
    query: &str,
    mode: SearchModeArg,
) -> Result<Lists, CliError> {
    if !relay_supports(client, EXTENSION).await? {
        return Err(CliError::Other(format!(
            "this relay does not let a search choose its engine (missing \"{EXTENSION}\" in supported_extensions)"
        )));
    }
    let (postgres, opensearch) = futures_util::try_join!(
        search(client, query, mode, "postgres"),
        search(client, query, mode, "opensearch"),
    )?;
    // Postgres finds a message by the text it was posted with and OpenSearch
    // by its latest edit, so show the latest edit in both.
    let distinct: HashMap<EventId, &Event> = postgres
        .iter()
        .chain(&opensearch)
        .map(|event| (event.id, event))
        .collect();
    let texts: HashMap<EventId, String> =
        futures_util::stream::iter(distinct)
            .map(|(id, event)| async move {
                Ok::<_, CliError>((id, current_text(client, event).await?))
            })
            .buffer_unordered(4)
            .try_collect()
            .await?;
    let hits = |found: &[Event]| {
        found
            .iter()
            .map(|event| Hit {
                id: event.id.to_hex(),
                created_at: event.created_at.as_secs() as i64,
                text: texts[&event.id].clone(),
            })
            .collect()
    };
    Ok(Lists {
        postgres: hits(&postgres),
        opensearch: hits(&opensearch),
    })
}

/// The answer to a search that names its engine. A relay that ignores
/// `search_backend` answers with a bare array, which doesn't parse as this.
#[derive(Deserialize)]
struct Answer {
    search_backend: String,
    events: Vec<Event>,
}

async fn search(
    client: &BuzzClient,
    query: &str,
    mode: SearchModeArg,
    engine: &str,
) -> Result<Vec<Event>, CliError> {
    let mut filter = search_filter(Some(query), None, None, None, None, Some(FETCHED))?;
    filter["search_backend"] = serde_json::json!(engine);
    filter["search_mode"] = serde_json::json!(mode.label());
    let mut events = serde_json::from_str::<Answer>(&client.query(&filter).await?)
        .ok()
        .filter(|answer| answer.search_backend == engine)
        .ok_or_else(|| {
            CliError::Other(format!(
                "the relay did not answer as {engine}, so nothing was compared: \
                 part of it may be running an older version"
            ))
        })?
        .events;
    events.truncate(SHOWN);
    Ok(events)
}

/// The text message `event` has now.
async fn current_text(client: &BuzzClient, event: &Event) -> Result<String, CliError> {
    if !buzz_core::media::EDIT_GOVERNED_KINDS.contains(&event.kind.as_u16()) {
        return Ok(event.content.clone());
    }
    let json = serde_json::to_value(event)
        .map_err(|e| CliError::Other(format!("invalid search result: {e}")))?;
    let channel = channel_id_from_event(&event.id.to_hex(), &json)?;
    let current = super::edit::current_version(client, event.id, channel).await?;
    Ok(current.content)
}

/// Show both lists, Postgres' on top if `postgres_first`, and ask for a pick.
/// `None` when the person stops.
fn judge(
    input: &mut impl BufRead,
    out: &mut impl Write,
    query: &str,
    mode: SearchModeArg,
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
        mode: mode.label().into(),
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

/// One summary for each mode in `lines`, or for `mode` alone. The engines read
/// a query differently in each, so one win rate over both would mean nothing.
fn summarize(lines: &str, mode: Option<SearchModeArg>) -> Result<Vec<Summary>, CliError> {
    let mut by_mode = BTreeMap::<String, Vec<Comparison>>::new();
    for (index, line) in lines.lines().enumerate() {
        let comparison: Comparison = serde_json::from_str(line)
            .map_err(|e| CliError::Other(format!("line {} of the file: {e}", index + 1)))?;
        let of_mode = by_mode.entry(comparison.mode.clone()).or_default();
        of_mode.push(comparison);
    }
    if let Some(mode) = mode.map(SearchModeArg::label) {
        let comparisons = by_mode.remove(mode).unwrap_or_default();
        return Ok(vec![summary_of(mode.into(), &comparisons)]);
    }
    let summaries = by_mode.into_iter();
    Ok(summaries
        .map(|(mode, comparisons)| summary_of(mode, &comparisons))
        .collect())
}

fn summary_of(mode: String, comparisons: &[Comparison]) -> Summary {
    let count = |pick| comparisons.iter().filter(|c| c.pick == pick).count() as u32;
    let (postgres, opensearch) = (count(Pick::Postgres), count(Pick::OpenSearch));
    let win_rate = wilson(opensearch, postgres + opensearch);
    Summary {
        mode,
        comparisons: comparisons.len(),
        postgres,
        opensearch,
        ties: count(Pick::Tie),
        identical: comparisons.iter().filter(|c| c.identical).count() as u32,
        opensearch_win_rate: win_rate.map(|(rate, _)| rate),
        interval: win_rate.map(|(_, interval)| interval),
    }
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
            SearchModeArg::Prefix,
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
                    "at": 259_200, "mode": "prefix", "sort": "relevance",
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
        let mut summary = summarize(&file, None).unwrap();
        let summary = summary.remove(0);
        assert_eq!(summary.mode, "prefix");
        assert_eq!((summary.comparisons, summary.ties), (5, 1));
        assert_eq!((summary.postgres, summary.opensearch), (1, 3));
        assert_eq!(summary.opensearch_win_rate, Some(0.75));
        assert_eq!(summary.interval, wilson(3, 4).map(|(_, interval)| interval));
        // Each mode has its own rate, and there is none over both.
        let fulltext = line("a\n").replace("prefix", "fulltext");
        let both = file + &fulltext.repeat(2);
        let of = |mode| summarize(&both, mode).unwrap();
        let [fulltext] = of(Some(SearchModeArg::FullText)).try_into().unwrap();
        assert_eq!(fulltext.mode, "fulltext");
        assert_eq!((fulltext.comparisons, fulltext.postgres), (2, 2));
        let prefix = of(Some(SearchModeArg::Prefix));
        assert_eq!(prefix, std::slice::from_ref(&summary));
        assert_eq!(of(None), [fulltext, summary]);
        assert!(summarize("", None).unwrap().is_empty());
        let [none] = summarize("", Some(SearchModeArg::Prefix))
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!((none.comparisons, none.opensearch_win_rate), (0, None));
        let error = summarize(&(line("a\n") + "{}\n"), None)
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("line 2"), "{error}");
    }

    /// A relay whose engines answer with different lists, and what it was
    /// asked.
    struct Relay {
        extensions: Value,
        postgres: Vec<Event>,
        opensearch: Vec<Event>,
        /// The edit each message has now.
        edits: HashMap<String, Event>,
        gone: Option<String>,
        /// The engine it says answered, whichever was asked; `Null` for a
        /// version that doesn't say.
        answers_as: Option<Value>,
        asked: Mutex<Vec<Value>>,
    }

    impl Relay {
        fn answer(&self, filter: &Value) -> (axum::http::StatusCode, String) {
            let ok = |body: Value| (axum::http::StatusCode::OK, body.to_string());
            let Some(engine) = filter["search_backend"].as_str() else {
                let id = filter["ids"][0].as_str().unwrap();
                assert_eq!(filter["effective_edit"], 1);
                if self.gone.as_deref() == Some(id) {
                    return (axum::http::StatusCode::NOT_FOUND, "{}".into());
                }
                let mut found = self.postgres.iter().chain(&self.opensearch);
                let original = found.find(|event| event.id.to_hex() == id).unwrap();
                let edit = self.edits.get(id);
                return ok(json!({"effective_edit": 1, "original": original, "edit": edit}));
            };
            let events = match engine {
                "postgres" => &self.postgres,
                _ => &self.opensearch,
            };
            match &self.answers_as {
                Some(Value::Null) => ok(json!(events)),
                Some(other) => ok(json!({"search_backend": other, "events": events})),
                None => ok(json!({"search_backend": engine, "events": events})),
            }
        }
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
                    let answer = relay.answer(&filters[0]);
                    relay.asked.lock().unwrap().extend(filters);
                    answer
                }),
            )
            .with_state(Arc::clone(&relay));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let credentials = crate::credentials::Credentials::from_keys(Keys::generate());
        (BuzzClient::new(url, credentials).unwrap(), relay)
    }

    fn posted(count: usize) -> (Vec<Event>, Event) {
        let keys = Keys::generate();
        let channel = uuid::Uuid::new_v4().to_string();
        let event = |kind, text: &str, tags: Vec<[&str; 2]>| {
            let tags = tags.into_iter().map(|tag| Tag::parse(tag).unwrap());
            EventBuilder::new(Kind::Custom(kind), text)
                .tags(tags)
                .sign_with_keys(&keys)
                .unwrap()
        };
        let found: Vec<Event> = (0..count)
            .map(|n| event(9, &format!("jam {n}"), vec![["h", &channel]]))
            .collect();
        let target = found[count - 1].id.to_hex().to_uppercase();
        let edit = event(40003, "marmalade", vec![["h", &channel], ["e", &target]]);
        (found, edit)
    }

    /// Seven messages in Postgres' list and the last, edited, in OpenSearch's.
    fn relay() -> Relay {
        let (found, edit) = posted(7);
        Relay {
            extensions: json!([EXTENSION]),
            opensearch: vec![found[6].clone()],
            edits: HashMap::from([(found[6].id.to_hex(), edit)]),
            postgres: found,
            gone: None,
            answers_as: None,
            asked: Mutex::default(),
        }
    }

    #[tokio::test]
    async fn each_engine_is_asked_by_name_and_edits_are_shown() {
        let (client, relay) = serve(relay()).await;
        let lists = search_both(&client, "jam", SearchModeArg::Prefix)
            .await
            .unwrap();
        let texts = |hits: &[Hit]| hits.iter().map(|h| h.text.clone()).collect::<Vec<_>>();
        assert_eq!(
            texts(&lists.postgres),
            ["jam 0", "jam 1", "jam 2", "jam 3", "jam 4"]
        );
        assert_eq!(texts(&lists.opensearch), ["marmalade"]);
        // Each message shown is read by id for its latest edit: a batch of
        // edits is cut short when some have many.
        let asked = relay.asked.lock().unwrap();
        let (searches, reads): (Vec<_>, Vec<_>) = asked
            .iter()
            .partition(|filter| filter.get("search_backend").is_some());
        assert_eq!((searches.len(), reads.len()), (2, 6));
        assert!(searches.iter().all(|s| s["search_mode"] == "prefix"));
    }

    #[tokio::test]
    async fn a_search_is_made_as_the_app_makes_it_unless_told_otherwise() {
        for (mode, label) in [
            (None, "prefix"),
            (Some(SearchModeArg::Prefix), "prefix"),
            (Some(SearchModeArg::FullText), "fulltext"),
        ] {
            let (client, relay) = serve(relay()).await;
            let (mut answer, mut out) = (&b"a\n"[..], Vec::new());
            let judged = search_and_judge(&client, "jam", mode, &mut answer, &mut out, true);
            let judged = judged.await.unwrap().unwrap();
            assert_eq!(judged.mode, label, "saved with the answer");
            let asked = relay.asked.lock().unwrap();
            let searches = asked.iter().filter(|f| f.get("search_backend").is_some());
            let modes: Vec<_> = searches.map(|s| s["search_mode"].clone()).collect();
            assert_eq!(modes, [label, label]);
        }
    }

    #[tokio::test]
    async fn nothing_is_compared_unless_both_engines_say_they_answered() {
        // An older relay ignores `search_backend`, and would compare its one
        // engine with itself.
        let mut old = relay();
        old.extensions = json!([]);
        let (client, old) = serve(old).await;
        assert!(search_both(&client, "jam", SearchModeArg::FullText)
            .await
            .is_err());
        assert!(old.asked.lock().unwrap().is_empty());

        // Behind one address, one relay can advertise it and another answer.
        for answers_as in [Value::Null, json!("postgres")] {
            let mut mixed = relay();
            mixed.answers_as = Some(answers_as.clone());
            let (client, _) = serve(mixed).await;
            let error = search_both(&client, "jam", SearchModeArg::FullText)
                .await
                .err()
                .unwrap();
            assert!(
                error.to_string().contains("did not answer as"),
                "{answers_as}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn a_message_that_is_gone_ends_the_comparison() {
        let mut relay = relay();
        relay.gone = Some(relay.postgres[2].id.to_hex());
        let (client, _) = serve(relay).await;
        assert!(search_both(&client, "jam", SearchModeArg::FullText)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn an_agents_credentials_are_refused_before_any_search() {
        let (client, relay) = serve(relay()).await;
        let (owner, agent) = (Keys::generate(), Keys::generate());
        let json = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
        let tag = Tag::parse(serde_json::from_str::<Vec<String>>(&json).unwrap()).unwrap();
        // Only Unix has a desktop provider to add below.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut agents = vec![
            crate::credentials::Credentials::from_keys(agent.clone()).with_auth_tag(tag, json)
        ];
        // One the desktop signs for, with no auth tag of its own.
        #[cfg(unix)]
        {
            use crate::desktop_provider::{tests, Provider};
            let answers = tests::desktop_answers(agent, vec![client.relay_url().into()]);
            let (endpoint, _) = tests::provider(move |version, request| {
                let mut answer = answers(version, request);
                if let Some(result) = answer["result"].as_str() {
                    answer["result"] = result
                        .replace(r#""role":"owner""#, r#""role":"agent""#)
                        .into();
                }
                answer
            })
            .await;
            let provider = Provider::open(endpoint, "token".into(), true, client.relay_url())
                .await
                .unwrap()
                .unwrap_or_else(|_| panic!("the provider serves this relay"));
            let credentials = crate::credentials::Credentials::from_desktop(provider);
            agents.push(credentials.await.unwrap());
            assert!(agents[1].auth_tag().is_none());
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("results.jsonl");
        for credentials in agents {
            let client = BuzzClient::new(client.relay_url().into(), credentials).unwrap();
            let error = compare(&client, "jam", None, Some(file.clone()))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("an agent's"), "{error}");
        }
        assert!(relay.asked.lock().unwrap().is_empty() && !file.exists());
    }

    #[tokio::test]
    async fn each_relay_and_account_has_a_private_file() {
        let client = |url: &str, keys: &Keys| {
            let credentials = crate::credentials::Credentials::from_keys(keys.clone());
            BuzzClient::new(url.into(), credentials).unwrap()
        };
        let (one, two) = (Keys::generate(), Keys::generate());
        let paths = [
            default_file(&client("wss://a.example.org", &one)).unwrap(),
            default_file(&client("wss://a.example.org", &two)).unwrap(),
            default_file(&client("ws://a.example.org:3000/", &one)).unwrap(),
        ];
        assert_ne!(paths[0], paths[1]);
        assert_ne!(paths[0], paths[2]);
        let name = paths[2].file_name().unwrap().to_str().unwrap();
        let account = &one.public_key().to_hex()[..16];
        assert_eq!(name, format!("a.example.org_3000-{account}.jsonl"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new").join("results.jsonl");
        open(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
