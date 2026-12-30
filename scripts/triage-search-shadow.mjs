#!/usr/bin/env node
// Give every message a shadow search missed a cause.
//
// Reads "search shadow comparison" log lines, one JSON object per line, on
// stdin. Looks the missed ids up with `buzz-admin search-index lookup` and
// prints a JSON report: counts by query shape, outcome, list and cause, and
// one entry per missed id. Neither holds message or query text.
//
//   node scripts/triage-search-shadow.mjs [--freshness-secs 120] [-- buzz-admin]
//
// Everything after `--` is the command to run in place of `buzz-admin`, for
// example one that runs it inside a pod. Exits 0 when every lookup answered,
// 1 when one failed (its ids are "unresolved" in the report), when the index
// could not answer and is not retired, when a line names fewer missed ids than
// it counts or cannot say how many it missed (`incomplete` in the report), or
// when no shadow line was given or none of the searches gave an answer to
// compare, 2 on bad usage. A failure is named by kind only: what the command
// printed can name an operator, so run it yourself to see that.
//
// A prefix/relevance line with hits on both sides names no ids by design, and
// is not held to its count.
//
// Run it every few minutes: an edit, an owner link or a rebuild repairs a
// document, and then lag can no longer be told from a gap. Leave out lines
// younger than the freshness target, which may still be catching up. See
// "Triaging missed messages" in docs/opensearch-search-deployment.md.

import { spawnSync } from "node:child_process";
import { pathToFileURL } from "node:url";

/** Most ids `buzz-admin search-index lookup` takes. */
export const BATCH = 100;
/** Unmatched messages looked up per bucket on lines where they gate nothing. */
export const SAMPLE = 20;
/** How long a new message may take to become searchable. */
export const FRESHNESS_SECS = 120;
/** A message deleted this soon after the search may have left the index
 * before the check looked, so its absence there says nothing. */
const CHECK_SECS = 60;
const LOOKUP_TIMEOUT_MS = 60_000;

const LISTS = {
  pg_unindexed_ids: "unindexed",
  pg_filter_mismatch_ids: "filter_mismatch",
  pg_unmatched_ids: "unmatched",
  pg_late_ids: "late",
  pg_only_ids: "past_page",
};

/** The outcomes of a search that both answered, and of one that lacks an
 * answer, which says nothing about misses. */
const ANSWERED = new Set(["both_hits", "both_empty", "pg_only", "os_only"]);
const NO_ANSWER = new Set(["os_timeout", "os_failed", "pg_failed"]);
/** The outcomes with no miss to name. */
const NO_MISSES = new Set(["both_empty", "os_only", ...NO_ANSWER]);

const EVENT_ID = /^[0-9a-f]{64}$/;
const COMMUNITY = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const INDEX_NAME = /^[a-z0-9][a-z0-9._-]*$/;

/** The stored fields each filter a line can name reads. */
const FILTER_FIELDS = {
  authors: ["author"],
  from: ["author", "author_is_agent"],
  date_range: ["created_at"],
};
const ROW_STATUSES = new Set(["live", "deleted", "absent"]);
const INDEX_STATUSES = new Set(["present", "missing", "error"]);
const INDEX_STATES = new Set(["building", "active", "retiring", "retired"]);
const FIELD_NAME = /^[a-z][a-z0-9_]{0,39}$/;

const isTime = (value) => typeof value === "string" && !Number.isNaN(Date.parse(value));
const seconds = (from, to) => (Date.parse(to) - Date.parse(from)) / 1000;

/** The shadow lines of `text`, and how many other lines it holds. */
export function parseLines(text) {
  const lines = [];
  let ignored = 0;
  for (const raw of text.split("\n")) {
    if (!raw.trim()) continue;
    let line = null;
    try {
      line = JSON.parse(raw);
    } catch {
      // Counted below: another program's output, or a cut-off line.
    }
    if (line?.message === "search shadow comparison") lines.push(line);
    else ignored += 1;
  }
  return { lines, ignored };
}

const wordBucket = (count) => (count >= 4 ? "4+" : count >= 2 ? "2-3" : "1");
const lastWordBucket = (length) =>
  length >= 7 ? "7+" : length >= 3 ? "3-6" : "<3";

/** The categories every metric is reported by. */
function category(line) {
  return {
    shape: `${line.mode}/${line.sort}`,
    words: wordBucket(line.word_count),
    last_word: line.mode === "prefix" ? lastWordBucket(line.last_word_len) : null,
    scope: line.channel_scope_count === 1 ? "conversation" : "global",
    per_page: line.per_page ?? null,
    filters: line.filters ?? null,
  };
}

/** How many misses `line` counts but does not name, or null when it cannot
 * say. A relay from before the id lists named none for some searches, and at
 * most three for the others. */
function unnamedMisses(line) {
  const { outcome, postgres_hits: hits, recall_at_page: recall } = line;
  if (NO_MISSES.has(outcome)) return 0;
  // The engines differ here by design, so the relay names none.
  if (outcome === "both_hits" && category(line).shape === "prefix/relevance") return 0;
  const counted =
    (outcome === "both_hits" || outcome === "pg_only") &&
    Number.isInteger(hits) &&
    hits > 0 &&
    typeof recall === "number" &&
    recall >= 0 &&
    recall <= 1;
  if (!counted) return null;
  const named = new Set(
    Object.keys(LISTS).flatMap((field) => (line[field] ?? "").split(",").filter(Boolean)),
  );
  return Math.max(0, Math.round(hits * (1 - recall)) - named.size);
}

/** Every missed id of `lines`, and whether it needs a lookup. */
export function missedIds(lines) {
  const missed = [];
  const sampled = new Map();
  for (const line of lines) {
    const checked = line.pg_only_check === "ok";
    const where = category(line);
    for (const [field, name] of Object.entries(LISTS)) {
      for (const eventId of (line[field] ?? "").split(",").filter(Boolean)) {
        const entry = {
          community: line.community,
          index: line.index_name ?? null,
          event_id: eventId,
          // Without a check the ids say only that they were missed.
          list: checked ? name : "unchecked",
          outcome: line.outcome,
          searched_at: line.searched_at ?? null,
          ...where,
          channels: line.channel_scope_count ?? 0,
          lookup: true,
        };
        if (entry.list === "past_page") entry.lookup = false;
        const gated =
          entry.list !== "unmatched" ||
          entry.shape === "fulltext/newest" ||
          entry.outcome === "pg_only";
        if (!gated) {
          const bucket = JSON.stringify(where);
          if (!sampled.has(bucket)) sampled.set(bucket, []);
          sampled.get(bucket).push(entry);
        }
        missed.push(entry);
      }
    }
  }
  // Event ids are hashes, so the lowest ones are a fair sample, and the same
  // one on every run.
  for (const bucket of sampled.values()) {
    const ids = [...new Set(bucket.map((entry) => entry.event_id))].sort();
    const chosen = new Set(ids.slice(0, SAMPLE));
    for (const entry of bucket) entry.lookup = chosen.has(entry.event_id);
  }
  return missed;
}

const key = (entry) => `${entry.community} ${entry.index} ${entry.event_id}`;

/** Whether the line named everything a lookup needs. Checked before any of
 * it reaches a command line. */
const wellFormed = (entry) =>
  COMMUNITY.test(entry.community) &&
  INDEX_NAME.test(entry.index ?? "") &&
  EVENT_ID.test(entry.event_id) &&
  isTime(entry.searched_at);

/** The lookups `missed` needs: each message once per community and index. */
export function batches(missed) {
  const groups = new Map();
  for (const entry of missed) {
    if (!entry.lookup || !wellFormed(entry)) continue;
    const group = `${entry.community} ${entry.index}`;
    if (!groups.has(group)) {
      groups.set(group, {
        community: entry.community,
        index: entry.index,
        ids: new Set(),
      });
    }
    groups.get(group).ids.add(entry.event_id);
  }
  return [...groups.values()].flatMap(({ community, index, ids }) => {
    const all = [...ids];
    const split = [];
    for (let i = 0; i < all.length; i += BATCH) {
      split.push({ community, index, ids: all.slice(i, i + BATCH) });
    }
    return split;
  });
}

/** The stored fields that could have kept `entry` out of its search: every
 * shadowed search names its kinds, and the line says what else it filters by. */
function filterFields(entry) {
  const named = (entry.filters ?? "").split(",").flatMap((name) => FILTER_FIELDS[name] ?? []);
  return new Set(["kind", ...(entry.channels > 0 ? ["channel"] : []), ...named]);
}

const unresolved = (reason) => ({ cause: "unresolved", reason });

/**
 * The cause of one missed id. `found` is its entry in a lookup's `messages`
 * and `lookup` the whole answer; both are undefined when the lookup failed.
 *
 * Only `confirmed_lag`, `edited`, `text_difference` and `deleted` explain a
 * miss. `edited` and `text_difference` are inferred: Postgres searches a
 * message's first text and the index its latest, and neither text is read.
 */
export function cause(entry, found, lookup, freshness = FRESHNESS_SECS) {
  if (entry.list === "past_page") {
    return { cause: "past_page", reason: "matched, and may rank below the page" };
  }
  if (!wellFormed(entry)) return unresolved("the line lacks a field to look it up by");
  if (!entry.lookup) return { cause: "not_sampled", reason: "over the sample size" };

  const stale = found?.index.stale_fields ?? [];
  const could = filterFields(entry);
  const filtering = stale.filter((field) => could.has(field));
  // The search-time check already settled this one. The lookup only adds
  // which fields are still out of date.
  if (entry.list === "filter_mismatch") {
    const queued = found?.outbox.parked
      ? "; an update is parked"
      : found?.outbox.pending
        ? "; an update is queued"
        : "";
    return {
      cause: "stale_filter_field",
      reason: stale.length
        ? `still out of date: ${stale.join(", ")}${queued}`
        : `no field is out of date now, or the lookup could not tell${queued}`,
    };
  }
  if (!found) return unresolved("the lookup failed");
  if (found.outbox.parked) return { cause: "parked", reason: "an index update is parked" };

  const { postgres: row, index } = found;
  /** Seconds from `at` to the search: negative is after it, null is never. */
  const before = (at) => (at ? seconds(at, entry.searched_at) : null);
  const age = before(row.received_at);
  const old = age !== null && age > freshness;
  const deletedAfter = row.deleted_at ? -before(row.deleted_at) : null;
  // Storing an edit writes the document again, and so does deleting one.
  const edited = before(row.last_edit_activity);
  const editedSince = edited !== null && edited < 0;
  const justEdited = edited !== null && edited >= 0 && edited <= freshness;
  const gone = row.status !== "live";
  const absent = index.status === "missing";

  if (entry.list === "unindexed") {
    // A fact of the search, which nothing that happened since can undo: the
    // index lacked a message that was no longer new.
    const deletedDuringCheck = deletedAfter !== null && deletedAfter <= CHECK_SECS;
    if (old && !deletedDuringCheck) {
      return {
        cause: "missing",
        reason: absent ? "still not in the index" : "too old at the search to be lag",
      };
    }
  }
  if (gone && (entry.list === "unindexed" || entry.list === "unmatched")) {
    return deletedAfter !== null && deletedAfter < 0
      ? unresolved("deleted before the search")
      : { cause: "deleted", reason: "deleted since the search" };
  }
  if (gone) return unresolved("deleted, so there is nothing left to compare");
  if (lookup.index_state === "retired") return unresolved("the index is retired");
  if (index.status === "error") return unresolved("the index could not answer");

  if (absent) {
    if (entry.list === "unmatched" || entry.list === "late") {
      return unresolved("the check saw it in the index, which no longer holds it");
    }
    if (seconds(row.received_at, lookup.checked_at) <= freshness) {
      return unresolved("looked up while the message was still new; run again later");
    }
    if (lookup.index_state === "retiring" && !old) {
      return unresolved("the index stopped taking writes");
    }
    return { cause: "missing", reason: "still not in the index" };
  }

  if (entry.list === "unindexed" || entry.list === "late") {
    if (editedSince) return unresolved("edited since, which may have repaired it");
    if (old && justEdited) {
      return unresolved("an old message edited just before: lag, or a gap the edit repaired");
    }
    if (old) return unresolved("too old at the search to be lag");
    // Being indexed may not have been enough to be found. The check saw a late
    // one pass the filters, so a field out of date now did not hide that one.
    if (entry.list === "unindexed" && filtering.length) {
      return unresolved(`in the index now, but still out of date: ${filtering.join(", ")}`);
    }
    return { cause: "confirmed_lag", reason: "new at the search, and in the index now" };
  }
  if (entry.list === "unchecked") {
    if (filtering.length) {
      return { cause: "stale_filter_field", reason: `out of date: ${filtering.join(", ")}` };
    }
    return unresolved("no check ran, and the index holds it now");
  }

  // Unmatched: indexed, passing the filters, and another text.
  if (editedSince) return unresolved("edited since the search");
  if (justEdited) return unresolved("edited just before, so the index may have held either text");
  if (found.outbox.pending || stale.length) {
    return unresolved("the document is out of date now");
  }
  return row.latest_edit
    ? { cause: "edited", reason: "inferred: edited long enough before to be indexed" }
    : { cause: "text_difference", reason: "inferred: everything but the text is ruled out" };
}

/** A failed lookup, in words that hold nothing the command printed. */
class LookupFailure extends Error {}

/** Whether `row` has every time a cause is judged by. */
function wholeRow(row) {
  if (row?.status === "absent") return true;
  const { last_edit_activity: edited, latest_edit: edit } = row ?? {};
  return (
    ROW_STATUSES.has(row?.status) &&
    isTime(row.received_at) &&
    (row.status === "live" ? row.deleted_at === null : isTime(row.deleted_at)) &&
    (edit === null || (isTime(edit?.created_at) && isTime(edit.received_at))) &&
    // Without it an edit since the search would go unseen.
    (isTime(edited) || (edited === null && edit === null))
  );
}

/** Whether `index` says how the document of a `status` row stands. */
function wholeDocument(index, status) {
  const stale = index?.stale_fields;
  if (index?.status !== "present") {
    return INDEX_STATUSES.has(index?.status) && stale === undefined;
  }
  return Array.isArray(stale)
    ? stale.every((field) => typeof field === "string" && FIELD_NAME.test(field))
    : stale === null && status !== "live";
}

/** Refuse an answer that is not to `batch`, or lacks something a cause is
 * judged by: a command that drops `--index` reads the active index, which
 * proves nothing about the one searched. */
function checkAnswer(batch, lookup) {
  if (lookup?.community !== batch.community || lookup.index !== batch.index) {
    throw new LookupFailure("the lookup answered for another community or index");
  }
  const messages = Array.isArray(lookup.messages) ? lookup.messages : [];
  const answered = new Set(messages.map((message) => message?.event_id));
  const whole =
    messages.length === batch.ids.length &&
    batch.ids.every((id) => answered.has(id)) &&
    messages.every(
      ({ postgres, outbox, index }) =>
        wholeRow(postgres) &&
        wholeDocument(index, postgres.status) &&
        typeof outbox?.pending === "boolean" &&
        typeof outbox.parked === "boolean",
    );
  if (!whole || !INDEX_STATES.has(lookup.index_state) || !isTime(lookup.checked_at)) {
    throw new LookupFailure("the lookup's answer is incomplete");
  }
}

/** Look up and judge every missed id of `lines` with `look`. */
export function triage(lines, look, freshness = FRESHNESS_SECS) {
  const missed = missedIds(lines);
  const answers = new Map();
  const failures = [];
  const failed = ({ community, index }, error) => failures.push({ community, index, error });
  for (const batch of batches(missed)) {
    try {
      const lookup = look(batch);
      checkAnswer(batch, lookup);
      for (const found of lookup.messages) {
        answers.set(key({ ...batch, event_id: found.event_id }), { found, lookup });
      }
      // What Postgres said still counts. A retired index is gone for good, so
      // its silence is no failure.
      if (
        lookup.index_state !== "retired" &&
        lookup.messages.some(({ index }) => index.status === "error")
      ) {
        failed(batch, "the index could not answer");
      }
    } catch (error) {
      const kind = error instanceof LookupFailure ? error.message : "the lookup failed";
      failed(batch, kind);
    }
  }
  const shapes = {};
  const shapeOf = (name) => {
    shapes[name] ??= {
      comparisons: 0,
      outcomes: {},
      checks: {},
      missed: {},
      incomplete: { short_lines: 0, unnamed_ids: 0, uncounted_lines: 0 },
    };
    return shapes[name];
  };
  for (const line of lines) {
    const shape = shapeOf(category(line).shape);
    shape.comparisons += 1;
    const known = ANSWERED.has(line.outcome) || NO_ANSWER.has(line.outcome);
    const outcome = known ? line.outcome : "unknown";
    shape.outcomes[outcome] = (shape.outcomes[outcome] ?? 0) + 1;
    if (line.pg_only_check) {
      shape.checks[line.pg_only_check] = (shape.checks[line.pg_only_check] ?? 0) + 1;
    }
    const unnamed = unnamedMisses(line);
    if (unnamed === null) shape.incomplete.uncounted_lines += 1;
    else if (unnamed) {
      shape.incomplete.short_lines += 1;
      shape.incomplete.unnamed_ids += unnamed;
    }
  }
  const messages = missed.map(({ lookup: _, channels: __, ...entry }, i) => {
    const answer = answers.get(key(entry));
    const judged = {
      ...entry,
      ...cause(missed[i], answer?.found, answer?.lookup, freshness),
    };
    const counts = (shapeOf(entry.shape).missed[entry.list] ??= {});
    counts[judged.cause] = (counts[judged.cause] ?? 0) + 1;
    return judged;
  });
  return { shapes, failures, messages };
}

/** Run one lookup with `command`, a program and its first arguments. */
export function runLookup([program, ...args], { community, index, ids }) {
  const run = spawnSync(
    program,
    [...args, "search-index", "lookup", `--index=${index}`, community, ...ids],
    { encoding: "utf8", timeout: LOOKUP_TIMEOUT_MS, maxBuffer: 16 * 1024 * 1024 },
  );
  if (run.error?.code === "ETIMEDOUT") throw new LookupFailure("the lookup timed out");
  if (run.error) throw new LookupFailure("the lookup could not be run");
  if (run.status !== 0) {
    throw new LookupFailure(`the lookup exited with ${run.status ?? run.signal}`);
  }
  try {
    return JSON.parse(run.stdout);
  } catch {
    throw new LookupFailure("the lookup printed no JSON");
  }
}

function options(argv) {
  const split = argv.indexOf("--");
  const own = split === -1 ? argv : argv.slice(0, split);
  const command = split === -1 ? ["buzz-admin"] : argv.slice(split + 1);
  let freshness = FRESHNESS_SECS;
  if (own.length === 2 && own[0] === "--freshness-secs") freshness = Number(own[1]);
  else if (own.length) return null;
  return Number.isFinite(freshness) && freshness > 0 && command.length ? { freshness, command } : null;
}

async function main() {
  const chosen = options(process.argv.slice(2));
  if (!chosen) {
    console.error("usage: triage-search-shadow.mjs [--freshness-secs N] [-- COMMAND...]");
    return 2;
  }
  let text = "";
  process.stdin.setEncoding("utf8");
  for await (const chunk of process.stdin) text += chunk;
  const { lines, ignored } = parseLines(text);
  const report = triage(
    lines,
    (batch) => runLookup(chosen.command, batch),
    chosen.freshness,
  );
  console.log(JSON.stringify({ lines: lines.length, ignored_lines: ignored, ...report }, null, 2));
  for (const { index, error } of report.failures) console.error(`${index}: ${error}`);
  let incomplete = false;
  for (const [shape, { outcomes, incomplete: found }] of Object.entries(report.shapes)) {
    const { short_lines: short, unnamed_ids: unnamed, uncounted_lines: uncounted } = found;
    const failed = Object.entries(outcomes).filter(([outcome]) => NO_ANSWER.has(outcome));
    if (failed.length) {
      const kinds = failed.map(([outcome, count]) => `${outcome} ${count}`).join(", ");
      console.error(`${shape}: searches without an answer to compare: ${kinds}`);
    }
    if (short) console.error(`${shape}: misses without an id: ${unnamed} (lines: ${short})`);
    if (uncounted) console.error(`${shape}: lines without a count of misses: ${uncounted}`);
    incomplete ||= short + uncounted > 0;
  }
  if (!lines.length) {
    console.error("no shadow lines were given, so this says nothing about misses");
    return 1;
  }
  if (!lines.some((line) => ANSWERED.has(line.outcome))) {
    console.error("no search gave an answer to compare, so this says nothing about misses");
    return 1;
  }
  return report.failures.length || incomplete ? 1 : 0;
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  process.exitCode = await main();
}
