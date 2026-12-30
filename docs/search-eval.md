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
pass `--relay-pubkey`, or it is taken from `BUZZ_RELAY_PRIVATE_KEY`. It evaluates the community of `RELAY_URL`;
`--host` names another one. The report goes to standard output and errors to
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

A probe run makes up to 450 searches per engine, one at a time. It leaves out
messages younger than an hour (`--min-age-secs`), so OpenSearch's indexing
delay doesn't count against it. A search that fails, or whose hits can't be
read, is tried once more. If it fails again, its probe is left out of the
scores and listed under `failed`. After five failures in a row on one engine the
command gives up and prints no report.

`index` names the OpenSearch index that was searched and its mapping version,
and is `null` in a report of Postgres alone. If another index becomes active
during a run, the command fails, and you can run it again.

Messages are drawn around random times, in equal parts by age and by author
(person or agent). One that follows a quiet spell is likelier to be drawn than
one from a busy hour. Messages of the [canary](#post-the-canary) are never
drawn.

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
| `prefix2` | The words of `rare2`, in `prefix` mode | Both engines find it |
| `prefix3` | The words of `rare3`, in `prefix` mode | Both engines find it |
| `url` | A link's host and longest path segment | Postgres finds it only if the message also holds the segment outside the link |
| `accent` | A word without its accents, and another word | Postgres can't find it |
| `stem` | The singular of a plural, and another word | Postgres can't find it |
| `partial` | The two rarest words, the last one half typed | OpenSearch may miss it |
| `partial1` | The rarest word, half typed | OpenSearch can't find it |

The app searches in `prefix` mode, in which the last word may be the start of a
longer one, unless the search has quotes or excludes a word. `prefix2`, `prefix3`,
`partial` and `partial1` run in that mode, and the others in `fulltext`.

Words joined to others, such as `search/index.rs` or `a.b.c`, are never used
as query words. Postgres stores them as one word, so it would always miss. Nor
are words that Postgres can't find because of the characters around them, such
as `/deploy`, `~deploy`, `<rollback>`, `&deploy;`, `-3rd` or `_deploy._`. Any
word between a `<` and a later `>`, after `<script` or `<style`, or with an emoji
or another symbol outside ASCII attached is left out too, though Postgres finds
some of those. Words that Postgres splits or shortens are left out as well, such
as `7e3fa`, which it reads as `7e3` and `fa`, and `km²`: in `prefix` mode it finds
nothing when the last part has fewer than three characters. No probe shows how
well either engine finds file paths and identifiers.

For each shape and engine, the report gives:

- `mrr`: the mean of 1 / rank, counting a miss as 0
- `top1` and `top3`: the share of messages ranked first, and in the first
  three
- `recall60`: the share found in the engine's first 60 hits, the page size a client
  asks for

When both engines ran, `paired` gives OpenSearch minus Postgres with a 95%
interval. Three means follow, each giving its shapes the same weight:

- `gated_mean`: `rare2` and `rare3`. This is the one to decide on, since it
  compares ranking alone
- `gated_mean_with_url`: the same with `url`. Postgres stores a link's path as
  one word and so misses nearly every `url` probe
- `full_mean`: the same with `url`, `accent` and `stem`. Postgres can't answer
  the last two whatever its ranking

A shape without probes has no scores, and neither has a mean that includes it:
`engines` is empty. If no probe could be scored at all, as in a community that
holds only the canary, the command says so on standard error. Such a report says
nothing about either engine.

To print the scores as a table:

```bash
jq -r '.shapes[] | .shape as $s | .probes as $n | .engines | to_entries[]
  | [$s, .key, $n, .value.mrr, .value.top3, .value.recall60] | @tsv' probe.json
```

## Read an invariants report

| Rule | Meaning |
| --- | --- |
| `exact_text_first` | Searching a message's whole text finds it first |
| `filter_subset` | Of the hits without a filter, the filter keeps those that satisfy it, and no others |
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

Each check on live messages starts from one message, and fails if the search
doesn't find that message. One changed during the check is `inconclusive`.

A check whose search fails twice is `inconclusive` too, and the run goes on. One
such check on the canary keeps its verdict from being `pass`, so run it again.
After five failures in a row on one engine the run ends. It still prints what it
checked until then, with the reason under `stopped`, and exits with 1.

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
