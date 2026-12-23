# Search evaluation

`buzz-admin search-eval` measures how well message search works, on Postgres,
on OpenSearch, or on both. Use it to compare the two engines before moving
searches from one to the other, and to check a change to the index or to
ranking.

- **It only reads.** It never changes which engine serves searches, and its
  searches count in no search metric.
- **It uses listed public channels only.** Private channels, direct messages
  and unlisted channels are never read. Access is checked again each time a
  message's text is read.
- **It stores no text.** A report holds event ids, ranks, scores and who wrote
  a message (a person or an agent). Queries are rebuilt from the messages.

## Run it

Run it where the relay runs, so it reads the same `DATABASE_URL`,
`READ_DATABASE_URL`, `RELAY_URL` and `BUZZ_OPENSEARCH_*` variables. It also
needs the relay's public key, to count the relay's own messages as an agent's:
pass `--relay-pubkey`, or it is taken from `BUZZ_RELAY_PRIVATE_KEY`. It
evaluates the community of `RELAY_URL`; `--host` names another one. The report
goes to standard output and errors to
standard error.

```bash
# Both engines.
buzz-admin search-eval probe > probe.json

# Postgres alone. OpenSearch is not contacted.
buzz-admin search-eval probe --postgres-only > baseline.json

# The same probes again, for example after an index change.
buzz-admin search-eval probe --report probe.json > after.json

# Rules every engine must follow.
buzz-admin search-eval invariants > invariants.json
```

A probe run makes up to 350 searches per engine, one at a time. It leaves out
messages younger than an hour (`--min-age-secs`), so OpenSearch's indexing
delay doesn't count against it. A search that fails, or whose hits can't be
read, is tried once more. If it fails again, its probe is left out of the
scores and listed under `failed`. After five failures in a row the command
gives up and prints no report.

Messages are drawn around random times, in equal parts by age and by author
(person or agent). One that follows a quiet spell is likelier to be drawn than
one from a busy hour.

Edited messages are left out, because OpenSearch searches the edited text and
Postgres the original. A message whose edit was deleted has one text again, and
is used from an hour later. If OpenSearch still holds the deleted edit by then,
its indexing is behind and the miss counts against it.

## Read a probe report

A probe is a query made by rule from one message. The better an engine is, the
nearer to the top that message ranks.

| Shape | Query | What to expect |
| --- | --- | --- |
| `rare2` | The message's two rarest words | Both engines find it |
| `rare3` | Its three rarest words | Both engines find it |
| `url` | A link's host and longest path segment | Postgres finds it only if the message also holds the segment outside the link |
| `accent` | A word without its accents, and another word | Postgres can't find it |
| `stem` | The singular of a plural, and another word | Postgres can't find it |
| `partial` | The two rarest words, the last one half typed | OpenSearch may miss it |
| `partial1` | The rarest word, half typed | OpenSearch can't find it |

Words joined to others, such as `search/index.rs` or `a.b.c`, are never used
as query words. Postgres stores them as one word, so it would always miss. No
probe shows how well either engine finds file paths and identifiers.

For each shape and engine, the report gives:

- `mrr`: the mean of 1 / rank, counting a miss as 0
- `top1` and `top3`: the share of messages ranked first, and in the first
  three
- `recall60`: the share found in the first 60 hits, which is all a client
  fetches

When both engines ran, `paired` gives OpenSearch minus Postgres with a 95%
interval. Three means follow, each giving its shapes the same weight:

- `gated_mean`: `rare2` and `rare3`. This is the one to decide on, since it
  compares ranking alone
- `gated_mean_with_url`: the same with `url`. Postgres stores a link's path as
  one word and so misses nearly every `url` probe
- `full_mean`: the same with `url`, `accent` and `stem`. Postgres can't answer
  the last two whatever its ranking

To print the scores as a table:

```bash
jq -r '.shapes[] | .shape as $s | .probes as $n | .engines | to_entries[]
  | [$s, .key, $n, .value.mrr, .value.top3, .value.recall60] | @tsv' probe.json
```

## Compare two reports

`compare` shows what changed for the searches two probe reports share, for
example before and after an index change:

```bash
buzz-admin search-eval probe > before.json
# Make the change.
buzz-admin search-eval probe --report before.json > after.json
buzz-admin search-eval compare before.json after.json
```

For each engine and shape it gives the change in `mrr` with a 95% interval, and
lists the messages that rank higher (`better`) and lower (`worse`). Searches in
one report only are counted and left out. It needs no database.

## Judge side by side

`side-by-side` shows a person the first five hits of each engine for the
queries of a probe report, without saying which list is whose:

```bash
buzz-admin search-eval side-by-side probe.json \
  --judgments judgments.json --comparisons 100 > side-by-side.json
```

- The report can't have failed searches, other than of `partial` and `partial1`.
  The [verdict](#reach-a-verdict) would need it run again, and the judging would
  be wasted.
- For each query, grade every message 2 (what the searcher wanted), 1 (related)
  or 0 (not relevant), then pick the better list or a tie.
- `--comparisons` is how many to judge, and is fixed when the file is made.
  Deciding when to stop by the result would make a win likelier than it is.
- Each answer is saved at once. Type `q` to stop, and run the same command to go
  on. The result is printed at the end only, so that knowing who leads doesn't
  sway the rest.
- It runs in a terminal only: the lists are for a person to read.
- The judgments file holds ids, grades and picks, and no text. Every message is
  read again just before it is shown. If one was deleted or its channel
  unlisted, the comparison is skipped and another takes its place. The result
  counts these as `hidden_hit`. If there are many, find out whether OpenSearch
  keeps returning messages that are gone.
- Two equal lists are recorded as a tie without asking.

In the result, `gated.win_rate` is the share of picks OpenSearch won, ties left
out, with its 95% interval. It covers `rare2`, `rare3` and `url`, the shapes
whose picks the [verdict](#reach-a-verdict) counts. That is one more than in a
probe report's `gated_mean`, which leaves out `url`. `gated_with_folding` adds
`accent` and `stem`, which Postgres can't answer whatever its ranking, and
`shapes` gives each shape on its own.

The verdict needs 30 counted picks that weren't ties. Two comparisons in five
are of `accent` and `stem`, and rare words often give equal lists, so ask for
many more than 30. To judge only what counts, add `--shapes rare2,rare3,url`.

## Compare on your own searches

Probes are made from public messages. To see how the engines do on what people
really look for, direct messages included, let them compare their own searches.
Turn on the live setting `buzz.relay.search.backend-choice-enabled` for the
community (off by default; `BUZZ_SEARCH_BACKEND_CHOICE_ENABLED=true` without a
flag provider). The relay needs OpenSearch configured. Each person then runs:

```bash
buzz messages compare "quarterly planning notes"
```

- It shows the first five hits of each engine without saying which is whose, and
  asks for the better list or a tie. It finds only what that person can read.
- The answer is added to a file on their computer, one for each relay and
  account: message ids, the number of words, the length of the last word and the
  pick. No text is saved.
- The lists are for a person to judge, so it needs a terminal and refuses an
  agent's credentials when they have an auth tag or come from the desktop app.
  It can't recognize a bare agent key, or tell who types the answer.
- Nothing is compared unless each engine confirms that it answered, so a relay
  that is part-way through an upgrade gives an error. So does a message that was
  deleted while the lists were being fetched. Run it again.
- A search that OpenSearch can't serve, such as a `"quoted phrase"`, is an
  error. Postgres never answers in its place.

`buzz messages compare --summary` prints the counts and the share of picks
OpenSearch won, with its 95% interval. It is no part of the
[verdict](#reach-a-verdict): a few people's searches are too few to decide on.

## Reach a verdict

`gate` reads saved reports and says whether they support moving searches to
OpenSearch. It needs no database:

```bash
buzz-admin search-eval gate --baseline baseline.json \
  --probes day1.json day2.json day3.json day4.json day5.json day6.json day7.json \
  --invariants invariants.json --judgments judgments.json \
  --margin-mrr "$MRR" --margin-top3 "$TOP3" --margin-recall60 "$RECALL60" \
  --tolerance "$TOLERANCE"
```

Fix the margins and the tolerance from the baseline, before anyone sees
OpenSearch's scores. They have no defaults: the gates that need a missing one
are `inconclusive`. All are between 0 and 1, so `0.05` is five points of `mrr`
or five in a hundred messages. The baseline is a `--postgres-only` report. Give
one probe report a day: if you ran one again, leave the first run out.

OpenSearch has to win on the mean of `rare2` and `rare3`. `url` is left out
because Postgres misses nearly every one by the way it stores links, so a win
there says little about ranking. It still counts in `no_shape_worse` and
`side_by_side`. `--clear-win-shapes` changes the shapes in that mean. If you
need it, fix it with the margins.

| Gate | Passes when |
| --- | --- |
| `source` | There are reports from 7 different days, all later than the baseline. Neither they nor the baseline have failed searches |
| `invariants` | Every invariants report is later than the baseline, and from the first probe report's day or later. OpenSearch passes the canary in every one, and has no failure on live messages, or `--live-failures-explained` says each is explained |
| `clear_win` | Over `rare2` and `rare3`, or the `--clear-win-shapes` given, `mrr`, `top3` and `recall60` each improve by their margin, and each interval is above zero. A measure where the baseline is 0.95 or more only has to be no worse. If all three are, the gate is `inconclusive`. Each shape needs 100 different messages |
| `no_shape_worse` | For each shape but `partial` and `partial1`, no interval goes further below zero than the tolerance. Each shape needs 100 different messages |
| `side_by_side` | The judgments are of one of the probe reports, and `rare2`, `rare3` and `url` were each judged. Every comparison is judged. Of the picks of those three shapes, at least 30 weren't ties, and the win rate's interval is above one half |

`partial` and `partial1` count in no gate. The verdict is `fail` if a gate
fails, and `inconclusive` if one is inconclusive and none fails. `reasons` says
what kept each gate from passing. A message drawn on several days counts once
in the intervals.

## Watch the trend

A relay can run the probes and the invariants itself, on both engines, and
publish the results as metrics. Use it to see a change between reports, for
example after an index rebuild. The [verdict](#reach-a-verdict) reads saved
reports only.

Turn on the live setting `buzz.relay.search.probe-enabled` for a community (off
by default). `BUZZ_SEARCH_PROBE_ENABLED=true` turns it on for every community.
The relay needs OpenSearch configured.

- One relay runs it, the one that holds the search indexer lease, also while
  indexing is paused. If the lease moves, the new holder starts over with a
  random wait of up to one interval.
- It waits about 6 hours after each round. `buzz.relay.search.probe-interval-secs`
  changes that, down to 60 seconds, and applies within a minute, without a
  restart.
- Each round first makes sure that every series exists, new ones at zero, and
  waits a minute for a scrape to see them. Scrape at least that often.
- It takes the enabled communities in turn, one search at a time, and gives each
  up to 10 minutes. A community turned on during a round starts with the next.
- [Post the canary](#post-the-canary) first. Without it, those checks count as
  `inconclusive`.

| Metric | Counts |
| --- | --- |
| `buzz_search_probe_results_total` | Probes, by `backend`, `shape` and the `rank` of the message: `1`, `2_3`, `4_60` or `missed` |
| `buzz_search_probe_reciprocal_rank` | A histogram of the reciprocal rank, by `backend` and `shape` |
| `buzz_search_probe_top10_hits_total` | Messages in the first ten hits, by `backend` and `author_kind`: `person` or `agent` |
| `buzz_search_invariant_checks_total` | Checks, by `backend`, `invariant` and `outcome`: `pass`, `fail` or `inconclusive` |
| `buzz_search_probe_runs_total` | Runs, by `outcome`: `ok`, `failed` or `timed_out` |

Each has a `community` label, the community's host: about 230 series for each
community, so turn it on for a few. They are counters and histograms, so sum
them over all relays and read ratios over a day or more. A shorter window can
hold one run or none:

```promql
# Mean reciprocal rank
sum by (community, backend, shape) (increase(buzz_search_probe_reciprocal_rank_sum[24h]))
  / sum by (community, backend, shape) (increase(buzz_search_probe_reciprocal_rank_count[24h]))

# Share of messages found first
sum by (community, backend, shape) (increase(buzz_search_probe_results_total{rank="1"}[24h]))
  / sum by (community, backend, shape) (increase(buzz_search_probe_results_total[24h]))
```

A run that ends as `failed` may have counted its probes already: they are counted
before the invariants start. Searches of the monitor count in none of the
serving or shadow metrics.

Alert when `buzz_search_probe_runs_total{outcome="ok"}` doesn't rise for a day:
no run has finished successfully, so the other metrics are missing results or
have no new ones.

Each run also logs the scores of each shape, the number of probes left out, and
the canary's verdict on target `buzz_search::eval`. The invariants metric counts
canary and live checks together, so read the canary's verdict there. The logs hold
no message text. For each probe's ids and ranks, run
`buzz-admin search-eval probe`.

## Read an invariants report

| Rule | Meaning |
| --- | --- |
| `exact_text_first` | Searching a message's whole text finds it first |
| `filter_subset` | Filtered hits satisfy the filter, and are found without it too |
| `newest_same_set` | Sorted by newest, both engines find the same messages, in order |
| `short_beats_scattered` | A short message with both words ranks above a long one where they are far apart |

`canary` is the verdict per engine on the [canary](#post-the-canary), and
`problems` lists each check that didn't pass, with its reason and event ids. A
failure on live messages is a defect to explain, not a verdict. Two are
expected:

- Postgres fails `exact_text_first` on a message with a link: it reads the
  `https:` apart from the rest in a query, but not in a message.
- A check is `inconclusive` when a search matches 500 messages or more, since
  neither engine returns more than that.

## Post the canary

The canary is eight short messages of made-up words, in
[`canary.json`](../crates/buzz-search/src/eval/canary.json). Post them once
per community. Until then, its checks are `inconclusive`.

1. Create a listed open channel, for example `search-canary`.
2. Post each message exactly as written: those marked `person` from a person's
   key, and those marked `agent` from an agent that has an owner. For example,
   with a person's key in `BUZZ_PRIVATE_KEY`:

   ```bash
   jq -r '.[] | select(.author == "person") | .text' canary.json |
     while IFS= read -r text; do
       buzz messages send --channel "$CHANNEL" --content "$text"
       sleep 1
     done
   ```

   Then the same with the agent's key and `"agent"`. The pause matters: the
   check of date filters needs messages posted at different times.
3. Wait an hour, then run `buzz-admin search-eval invariants`.

Don't edit, delete or quote these messages, and don't use their made-up words
in any other listed channel. Each of those makes the canary unusable, and the
report says which message did it.
