#!/usr/bin/env node
// Give every message a shadow search missed a cause.
//
// Reads "search shadow comparison" log lines, one JSON object per line, on
// stdin. Looks the missed ids up with `buzz-admin search-index lookup` and
// prints a JSON report: counts by query shape, list and cause, and one entry
// per missed id. Neither holds message or query text.
//
//   node scripts/triage-search-shadow.mjs [--freshness-secs 120] [-- buzz-admin]
//
// Everything after `--` is the command to run in place of `buzz-admin`, for
// example one that runs it inside a pod. Exits 0 when every lookup answered,
// 1 when one failed (its ids are "unresolved" in the report), 2 on bad usage.
//
// Run it every few minutes: an edit, an owner link or a rebuild repairs a
// document, and then lag can no longer be told from a gap. Leave out lines
// younger than the freshness target, which may still be catching up. See
// "Triaging missed messages" in docs/opensearch-search-deployment.md.

import { spawnSync } from "node:child_process";
import { pathToFileURL } from "node:url";

/** Most ids `buzz-admin search-index lookup` takes. */
export const BATCH = 100;
/** Unmatched ids looked up per bucket on lines where they gate nothing. */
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

const EVENT_ID = /^[0-9a-f]{64}$/;
const COMMUNITY = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const INDEX_NAME = /^[a-z0-9][a-z0-9._-]*$/;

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
    bucket.sort((a, b) => (a.event_id < b.event_id ? -1 : 1));
    for (const entry of bucket.slice(SAMPLE)) entry.lookup = false;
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
  !Number.isNaN(Date.parse(entry.searched_at));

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

const unresolved = (reason) => ({ cause: "unresolved", reason });

/**
 * The cause of one missed id. `found` is its entry in a lookup's `messages`
 * and `lookup` the whole answer; both are undefined when the lookup failed.
 *
 * Only `confirmed_lag`, `edited`, `text_difference` and `deleted` explain a
 * miss. `text_difference` is inferred by ruling the others out.
 */
export function cause(entry, found, lookup, freshness = FRESHNESS_SECS) {
  if (entry.list === "past_page") {
    return { cause: "past_page", reason: "matched, and may rank below the page" };
  }
  if (!wellFormed(entry)) return unresolved("the line lacks a field to look it up by");
  if (!entry.lookup) return { cause: "not_sampled", reason: "over the sample size" };

  const row = found?.postgres;
  const index = found?.index;
  const stale = index?.stale_fields ?? [];
  // The search-time check already settled this one. The lookup only adds
  // which fields are still out of date.
  if (entry.list === "filter_mismatch") {
    const pending = found?.outbox.pending ? "; an update is queued" : "";
    return {
      cause: "stale_filter_field",
      reason: stale.length
        ? `still out of date: ${stale.join(", ")}${pending}`
        : "no field is out of date now, or the lookup could not tell",
    };
  }
  if (!found) return unresolved("the lookup failed");

  const age = row.received_at ? seconds(row.received_at, entry.searched_at) : null;
  const old = age !== null && age > freshness;
  const deletedAfter = row.deleted_at ? seconds(entry.searched_at, row.deleted_at) : null;
  const edited = row.latest_edit
    ? seconds(row.latest_edit.received_at, entry.searched_at) >= 0
      ? "before"
      : "since"
    : "never";
  const gone = row.status !== "live";
  const absent = index.status === "missing";
  const written = lookup.index_state !== "retiring" && lookup.index_state !== "retired";

  if (entry.list === "unindexed") {
    // A fact of the search, which nothing that happened since can undo: the
    // index lacked a message that was no longer new.
    const deletedDuringCheck = deletedAfter !== null && deletedAfter <= CHECK_SECS;
    if (found.outbox.parked) return { cause: "parked", reason: "an index update is parked" };
    if (old && !deletedDuringCheck) {
      return {
        cause: "missing",
        reason: absent ? "still not in the index" : "too old at the search to be lag",
      };
    }
    if (gone) {
      return deletedAfter !== null && deletedAfter < 0
        ? unresolved("deleted before the search")
        : { cause: "deleted", reason: "deleted since the search" };
    }
  }
  if (entry.list === "unchecked" && found.outbox.parked) {
    return { cause: "parked", reason: "an index update is parked" };
  }
  if (entry.list === "unmatched" && gone) {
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
    if (!written && !old) return unresolved("the index stopped taking writes");
    return { cause: "missing", reason: "still not in the index" };
  }

  if (entry.list === "unindexed" || entry.list === "late") {
    if (old) return unresolved("too old at the search to be lag");
    if (edited === "since") return unresolved("edited since, which may have repaired it");
    return { cause: "confirmed_lag", reason: "new at the search, and in the index now" };
  }
  if (entry.list === "unchecked") {
    return stale.length
      ? { cause: "stale_filter_field", reason: `out of date: ${stale.join(", ")}` }
      : unresolved("no check ran, and the index holds it now");
  }

  // Unmatched: indexed, passing the filters, and another text.
  if (found.outbox.parked) return { cause: "parked", reason: "an index update is parked" };
  if (edited === "since") return unresolved("edited since the search");
  if (found.outbox.pending || stale.length) {
    return unresolved("the document is out of date now");
  }
  return edited === "before"
    ? { cause: "edited", reason: "the index holds the edited text" }
    : { cause: "text_difference", reason: "inferred: everything but the text is ruled out" };
}

/** Look up and judge every missed id of `lines` with `look`. */
export function triage(lines, look, freshness = FRESHNESS_SECS) {
  const missed = missedIds(lines);
  const answers = new Map();
  const failures = [];
  for (const batch of batches(missed)) {
    try {
      const lookup = look(batch);
      for (const found of lookup.messages) {
        answers.set(key({ ...batch, event_id: found.event_id }), { found, lookup });
      }
    } catch (error) {
      failures.push({ community: batch.community, index: batch.index, error: error.message });
    }
  }
  const shapes = {};
  const shapeOf = (name) => {
    shapes[name] ??= { comparisons: 0, checks: {}, missed: {} };
    return shapes[name];
  };
  for (const line of lines) {
    const shape = shapeOf(category(line).shape);
    shape.comparisons += 1;
    if (line.pg_only_check) {
      shape.checks[line.pg_only_check] = (shape.checks[line.pg_only_check] ?? 0) + 1;
    }
  }
  const messages = missed.map(({ lookup: _, ...entry }, i) => {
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
  if (run.error) throw run.error;
  if (run.status !== 0) {
    throw new Error(`lookup exited ${run.status}: ${run.stderr.trim().slice(0, 500)}`);
  }
  return JSON.parse(run.stdout);
}

function options(argv) {
  const split = argv.indexOf("--");
  const own = split === -1 ? argv : argv.slice(0, split);
  const command = split === -1 ? ["buzz-admin"] : argv.slice(split + 1);
  let freshness = FRESHNESS_SECS;
  if (own.length === 2 && own[0] === "--freshness-secs") freshness = Number(own[1]);
  else if (own.length) return null;
  return freshness > 0 && command.length ? { freshness, command } : null;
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
  return report.failures.length ? 1 : 0;
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  process.exitCode = await main();
}
