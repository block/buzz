import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { BATCH, batches, missedIds, parseLines, SAMPLE, triage } from "./triage-search-shadow.mjs";

const COMMUNITY = "00000000-0000-4000-8000-000000000001";
const INDEX = "messages-v6-g1-aa";
const SEARCHED = "2026-01-01T12:00:00.000Z";
const id = (n) => n.toString(16).padStart(64, "0");
/** `secs` after the search; negative is before it. */
const at = (secs) => new Date(Date.parse(SEARCHED) + secs * 1000).toISOString();

/** A shadow line whose counts say it names every miss, unless `fields` says
 * otherwise. */
const line = (fields = {}) => ({
  message: "search shadow comparison",
  community: COMMUNITY,
  index_name: INDEX,
  searched_at: SEARCHED,
  mode: "fulltext",
  sort: "relevance",
  outcome: "both_hits",
  word_count: 2,
  last_word_len: 4,
  channel_scope_count: 0,
  per_page: 100,
  filters: "none",
  pg_only_check: "ok",
  postgres_hits: 10,
  recall_at_page: 1 - namedBy(fields) / 10,
  ...fields,
});
/** How many ids the lists in `fields` hold. */
const namedBy = (fields) =>
  Object.entries(fields)
    .filter(([field]) => field.endsWith("_ids"))
    .flatMap(([, ids]) => ids.split(",")).length;

/** A live, indexed, current message received 10 seconds before the search. */
const message = ({ postgres, outbox, index, ...rest } = {}) => ({
  event_id: id(1),
  postgres: {
    status: "live",
    received_at: at(-10),
    deleted_at: null,
    latest_edit: null,
    last_edit_activity: null,
    ...postgres,
  },
  outbox: { pending: false, parked: false, ...outbox },
  index: index ?? { status: "present", stale_fields: [] },
  ...rest,
});

const MISSING = { status: "missing" };
const OLD = { received_at: at(-3600) };
const editedAt = (secs) => ({
  latest_edit: { created_at: at(secs), received_at: at(secs) },
  last_edit_activity: at(secs),
});
/** What a lookup of `messages` in {@link INDEX} answers, 10 minutes later. */
const answered = (messages, fields = {}) => ({
  community: COMMUNITY,
  index: INDEX,
  index_state: "active",
  checked_at: at(600),
  messages,
  ...fields,
});

/** The cause given to id 1 in `list`, when a lookup 10 minutes after the
 * search answers `found`. */
function causeOf(list, found = message(), { answer = {}, fields = {}, failures = [] } = {}) {
  const lookup = answered([found], answer);
  const report = triage([line({ [list]: id(1), ...fields })], () => lookup);
  assert.deepEqual(
    report.failures.map((failure) => failure.error),
    failures,
  );
  assert.equal(report.messages.length, 1);
  return report.messages[0].cause;
}

/** A lookup no test should reach: `triage` reports what it throws. */
const neverCalled = () => {
  throw new Error("looked up");
};

test("a new message found on retry in the same index is confirmed lag", () => {
  for (const list of ["pg_unindexed_ids", "pg_late_ids"]) {
    assert.equal(causeOf(list), "confirmed_lag", list);
    // An edit before the search changes nothing; one since may be what
    // indexed the message.
    assert.equal(causeOf(list, message({ postgres: editedAt(-5) })), "confirmed_lag", list);
    assert.equal(causeOf(list, message({ postgres: editedAt(5) })), "unresolved", list);
    // The edit that repaired it may be deleted by now.
    const undone = { last_edit_activity: at(60) };
    assert.equal(causeOf(list, message({ postgres: undone })), "unresolved", list);
  }
});

test("lag is not confirmed while a field the search filters by is out of date", () => {
  const judged = (list, stale_fields, fields) => {
    const found = message({
      index: { status: "present", stale_fields },
      outbox: { pending: true },
    });
    return triage([line({ [list]: id(1), ...fields })], () => answered([found])).messages[0];
  };
  const agent = ["author_is_agent", "author_owner"];
  const from = judged("pg_unindexed_ids", agent, { filters: "from" });
  assert.equal(from.cause, "unresolved");
  // Only the field the search reads is named.
  assert.match(from.reason, /author_is_agent/);
  assert.doesNotMatch(from.reason, /author_owner/);
  assert.equal(judged("pg_unindexed_ids", ["kind"], {}).cause, "unresolved");
  // A field the search does not filter by could not have hidden the message.
  assert.equal(judged("pg_unindexed_ids", agent, { filters: "authors" }).cause, "confirmed_lag");
  assert.equal(judged("pg_unindexed_ids", ["channel"], {}).cause, "confirmed_lag");
  // The check saw a late one pass the filters just after the search, so what
  // is out of date now did not hide it then.
  assert.equal(judged("pg_late_ids", agent, { filters: "from" }).cause, "confirmed_lag");
});

test("the freshness target decides what is still lag", () => {
  const received = (secs) => message({ postgres: { received_at: at(-secs) } });
  assert.equal(causeOf("pg_unindexed_ids", received(120)), "confirmed_lag");
  assert.equal(causeOf("pg_unindexed_ids", received(121)), "missing");
  assert.equal(causeOf("pg_late_ids", received(121)), "unresolved");
});

test("a never-indexed message stays missing, whatever waits in the queue", () => {
  // The queue's age is a gauge over every community: another one's backlog
  // must not excuse this message. Its own waiting row does not either.
  for (const pending of [false, true]) {
    const found = message({ index: MISSING, outbox: { pending } });
    assert.equal(causeOf("pg_unindexed_ids", found), "missing", `pending ${pending}`);
  }
});

test("an old message repaired since the search still counts as missing", () => {
  const repaired = message({ postgres: { ...OLD, ...editedAt(30) } });
  assert.equal(causeOf("pg_unindexed_ids", repaired), "missing");
  // Deleting it later does not undo the gap either.
  const deleted = { ...OLD, status: "deleted", deleted_at: at(300) };
  assert.equal(
    causeOf("pg_unindexed_ids", message({ postgres: deleted, index: MISSING })),
    "missing",
  );
});

test("a message still new at the lookup is not called missing yet", () => {
  const answer = { checked_at: at(60) };
  const found = message({ index: MISSING });
  assert.equal(causeOf("pg_unindexed_ids", found, { answer }), "unresolved");
});

test("a retired index leaves lag unresolved, and an old gap missing", () => {
  const answer = { index_state: "retired" };
  const index = { status: "error", error: "the index is retired" };
  for (const list of ["pg_unindexed_ids", "pg_late_ids", "pg_unmatched_ids"]) {
    assert.equal(causeOf(list, message({ index }), { answer }), "unresolved", list);
  }
  assert.equal(
    causeOf("pg_unindexed_ids", message({ index, postgres: OLD }), { answer }),
    "missing",
  );
});

test("an index replaced since the search proves nothing by lacking a new message", () => {
  const answer = { index_state: "retiring" };
  const found = message({ index: MISSING });
  assert.equal(causeOf("pg_unindexed_ids", found, { answer }), "unresolved");
  // It can still confirm lag.
  assert.equal(causeOf("pg_unindexed_ids", message(), { answer }), "confirmed_lag");
});

test("an index error is never a missing message", () => {
  const index = { status: "error", error: "timed out" };
  const failures = ["the index could not answer"];
  for (const list of ["pg_unindexed_ids", "pg_late_ids", "pg_unmatched_ids", "pg_only_ids"]) {
    const fields = list === "pg_only_ids" ? { pg_only_check: "failed" } : {};
    assert.equal(causeOf(list, message({ index }), { fields, failures }), "unresolved", list);
  }
});

test("a parked row is named, before the gap it causes", () => {
  const outbox = { parked: true };
  assert.equal(causeOf("pg_unindexed_ids", message({ outbox, index: MISSING })), "parked");
  assert.equal(
    causeOf("pg_unindexed_ids", message({ outbox, index: MISSING, postgres: OLD })),
    "parked",
  );
  assert.equal(causeOf("pg_unmatched_ids", message({ outbox })), "parked");
  assert.equal(causeOf("pg_late_ids", message({ outbox })), "parked");
});

test("a filter mismatch stays one after its field is repaired", () => {
  const still = message({ index: { status: "present", stale_fields: ["author_owner"] } });
  const lookup = answered([still]);
  const [judged] = triage([line({ pg_filter_mismatch_ids: id(1) })], () => lookup).messages;
  assert.equal(judged.cause, "stale_filter_field");
  assert.match(judged.reason, /author_owner/);
  assert.equal(causeOf("pg_filter_mismatch_ids", message()), "stale_filter_field");
});

test("an unmatched message is edited, or inferred to differ by text", () => {
  const cases = [
    [message(), "text_difference"],
    [message({ postgres: editedAt(-121) }), "edited"],
    // The index may have held the text from before or after this one.
    [message({ postgres: editedAt(-120) }), "unresolved"],
    [message({ postgres: { last_edit_activity: at(-60) } }), "unresolved"],
    [message({ postgres: editedAt(60) }), "unresolved"],
    [message({ postgres: { ...editedAt(-600), last_edit_activity: at(60) } }), "unresolved"],
    // The index may still hold the text from before the edit.
    [message({ postgres: editedAt(-600), outbox: { pending: true } }), "unresolved"],
    [message({ index: { status: "present", stale_fields: ["has"] } }), "unresolved"],
    [message({ index: MISSING }), "unresolved"],
    [message({ postgres: { status: "deleted", deleted_at: at(60) } }), "deleted"],
    [message({ postgres: { status: "absent", received_at: null } }), "deleted"],
    [message({ postgres: { status: "deleted", deleted_at: at(-60) } }), "unresolved"],
  ];
  for (const [found, expected] of cases) {
    assert.equal(causeOf("pg_unmatched_ids", found), expected, JSON.stringify(found));
  }
});

test("without a check only what the lookup itself shows is a cause", () => {
  const cases = [
    [message({ index: MISSING }), "missing"],
    [message({ outbox: { parked: true } }), "parked"],
    [message({ index: { status: "present", stale_fields: ["kind"] } }), "stale_filter_field"],
    [message(), "unresolved"],
    [message({ postgres: editedAt(-60) }), "unresolved"],
    [message({ postgres: { status: "deleted", deleted_at: at(60) } }), "unresolved"],
  ];
  for (const check of ["skipped", "failed"]) {
    for (const [found, expected] of cases) {
      const fields = { pg_only_check: check };
      assert.equal(causeOf("pg_only_ids", found, { fields }), expected, JSON.stringify(found));
    }
  }
});

test("without a check only a field the search filters by explains a miss", () => {
  const causeWith = (field, fields) =>
    causeOf("pg_only_ids", message({ index: { status: "present", stale_fields: [field] } }), {
      fields: { pg_only_check: "failed", ...fields },
    });
  const scoped = { channel_scope_count: 3 };
  const cases = [
    ["kind", {}, true],
    ["channel", scoped, true],
    ["channel", {}, false],
    ["author", { filters: "authors" }, true],
    ["author", { filters: "none" }, false],
    ["author_is_agent", { filters: "authors,from" }, true],
    ["author_is_agent", { filters: "authors" }, false],
    ["created_at", { filters: "date_range" }, true],
    ["created_at", { filters: "from" }, false],
    ["mentions", { ...scoped, filters: "authors,from,date_range" }, false],
  ];
  for (const [field, fields, explains] of cases) {
    const expected = explains ? "stale_filter_field" : "unresolved";
    assert.equal(causeWith(field, fields), expected, `${field} ${JSON.stringify(fields)}`);
  }
});

test("an answer to another question is refused", () => {
  const good = answered([message()]);
  const bad = [
    answered([message()], { index: "messages-v6-g2-bb" }),
    answered([message()], { community: "00000000-0000-4000-8000-000000000002" }),
    answered([message()], { checked_at: undefined }),
    answered([]),
    answered([message({ event_id: id(2) })]),
    answered([message(), message()]),
    answered([message({ index: { status: "new_status" } })]),
    answered([message({ postgres: { status: "new_status" } })]),
    answered([message({ outbox: { parked: undefined } })]),
    answered([null]),
    null,
    answered([message()], { index_state: undefined }),
    answered([message()], { index_state: "new_state" }),
    ...[
      { received_at: null },
      { received_at: undefined },
      { received_at: "soon" },
      { deleted_at: undefined },
      { status: "deleted" },
      { last_edit_activity: undefined },
      { last_edit_activity: "soon" },
      { latest_edit: editedAt(-5).latest_edit },
      { deleted_at: at(100) },
      { ...editedAt(-300), latest_edit: undefined },
      { ...editedAt(-300), latest_edit: {} },
      { ...editedAt(-300), latest_edit: { created_at: at(-300) } },
      { ...editedAt(-300), latest_edit: { received_at: at(-300) } },
    ].map((postgres) => answered([message({ postgres })])),
    ...[undefined, null, "author", [null], ["someone@example.org"]].map((stale_fields) =>
      answered([message({ index: { status: "present", stale_fields } })]),
    ),
    ...["missing", "error"].map((status) =>
      answered([message({ index: { status, stale_fields: ["someone@example.org"] } })]),
    ),
  ];
  const judge = (lookup) => triage([line({ pg_unindexed_ids: id(1) })], () => lookup);
  assert.equal(judge(good).messages[0].cause, "confirmed_lag");
  for (const lookup of bad) {
    const report = judge(lookup);
    assert.equal(report.messages[0].cause, "unresolved", JSON.stringify(lookup));
    assert.equal(report.failures.length, 1, JSON.stringify(lookup));
    // This list prints the field names, so nothing else may reach it.
    const named = triage([line({ pg_filter_mismatch_ids: id(1) })], () => lookup);
    assert.equal(named.failures.length, 1);
    assert.doesNotMatch(JSON.stringify([report, named]), /someone/);
  }
  // A row that is not live has nothing for its document to differ from.
  const gone = { status: "deleted", deleted_at: at(100) };
  const leftover = { status: "present", stale_fields: null };
  for (const whole of [
    message({ postgres: gone, index: leftover }),
    message({ postgres: { status: "absent", received_at: null }, index: leftover }),
  ]) {
    assert.deepEqual(judge(answered([whole])).failures, [], JSON.stringify(whole));
  }
});

test("a checked match past the page needs no lookup", () => {
  const report = triage([line({ pg_only_ids: id(1) })], neverCalled);
  assert.deepEqual(report.failures, []);
  assert.equal(report.messages[0].cause, "past_page");
});

test("each message is looked up once per community and index, and judged per line", () => {
  const other = "00000000-0000-4000-8000-000000000002";
  const later = at(3600);
  const missed = missedIds([
    line({ pg_unindexed_ids: `${id(1)},${id(2)}` }),
    line({ pg_unindexed_ids: id(1), searched_at: later }),
    line({ pg_unindexed_ids: id(1), community: other }),
    line({ pg_unindexed_ids: id(1), index_name: "messages-v6-g2-bb" }),
  ]);
  assert.deepEqual(
    batches(missed).map(({ community, index, ids }) => [community, index, ids]),
    [
      [COMMUNITY, INDEX, [id(1), id(2)]],
      [other, INDEX, [id(1)]],
      [COMMUNITY, "messages-v6-g2-bb", [id(1)]],
    ],
  );
  const report = triage(
    [line({ pg_unindexed_ids: id(1) }), line({ pg_unindexed_ids: id(1), searched_at: later })],
    () => answered([message()], { checked_at: at(4000) }),
  );
  assert.deepEqual(
    report.messages.map((judged) => judged.cause),
    ["confirmed_lag", "missing"],
  );
});

test("one id in two communities or indexes gets each one's own answer", () => {
  const other = "00000000-0000-4000-8000-000000000002";
  const g2 = "messages-v6-g2-bb";
  const report = triage(
    [
      line({ pg_unindexed_ids: id(1) }),
      line({ pg_unindexed_ids: id(1), community: other }),
      line({ pg_unindexed_ids: id(1), index_name: g2 }),
    ],
    ({ community, index }) => {
      const found =
        community === other
          ? message({ index: MISSING })
          : index === g2
            ? message({ outbox: { parked: true } })
            : message();
      return answered([found], { community, index });
    },
  );
  assert.deepEqual(
    report.messages.map((judged) => judged.cause),
    ["confirmed_lag", "missing", "parked"],
  );
});

test("lookups stay within the command's limit", () => {
  const lines = Array.from({ length: BATCH + 1 }, (_, n) => line({ pg_late_ids: id(n) }));
  assert.deepEqual(
    batches(missedIds(lines)).map((batch) => batch.ids.length),
    [BATCH, 1],
  );
});

test("only unmatched ids that gate nothing are sampled", () => {
  const many = (fields, list = "pg_unmatched_ids") =>
    Array.from({ length: SAMPLE + 5 }, (_, n) => line({ [list]: id(n), ...fields }));
  const looked = (lines) => missedIds(lines).filter((entry) => entry.lookup).length;
  assert.equal(looked(many({})), SAMPLE);
  assert.equal(looked([...many({}), ...many({ per_page: 20 })]), 2 * SAMPLE, "per bucket");
  assert.equal(looked(many({ sort: "newest" })), SAMPLE + 5);
  assert.equal(looked(many({ outcome: "pg_only" })), SAMPLE + 5);
  assert.equal(looked(many({}, "pg_unindexed_ids")), SAMPLE + 5);
  assert.equal(looked(many({ pg_only_check: "skipped" }, "pg_only_ids")), SAMPLE + 5);
  // One message missed by many searches takes one place in the sample.
  const again = Array.from({ length: SAMPLE }, () => line({ pg_unmatched_ids: id(0) }));
  const [{ ids }] = batches(missedIds([...again, ...many({})]));
  assert.equal(ids.length, SAMPLE);

  const report = triage(many({}), ({ ids }) =>
    answered(ids.map((event_id) => message({ event_id }))),
  );
  assert.deepEqual(report.shapes["fulltext/relevance"], {
    comparisons: SAMPLE + 5,
    outcomes: { both_hits: SAMPLE + 5 },
    checks: { ok: SAMPLE + 5 },
    missed: { unmatched: { text_difference: SAMPLE, not_sampled: 5 } },
    incomplete: { short_lines: 0, unnamed_ids: 0, uncounted_lines: 0 },
  });
});

test("a line that names fewer misses than it counts is incomplete", () => {
  const none = { short_lines: 0, unnamed_ids: 0, uncounted_lines: 0 };
  const short = (unnamed_ids) => ({ short_lines: 1, unnamed_ids, uncounted_lines: 0 });
  const uncounted = { ...none, uncounted_lines: 1 };
  const three = { postgres_hits: 10, recall_at_page: 0.7 };
  const pgOnly = { outcome: "pg_only", postgres_hits: 10, recall_at_page: 0 };
  const cases = [
    // From a relay that named no misses here, or at most three.
    [three, short(3)],
    [{ ...pgOnly, pg_only_ids: [1, 2, 3].map(id).join() }, short(7)],
    [{ ...three, sort: "newest", pg_only_ids: id(1) }, short(2)],
    [{ ...three, mode: "prefix", sort: "newest" }, short(3)],
    // The ids count across the lists, and each once.
    [{ ...three, pg_unindexed_ids: id(1), pg_late_ids: id(2), pg_only_ids: id(3) }, none],
    [{ ...three, pg_unindexed_ids: `${id(1)},${id(1)}`, pg_late_ids: id(1) }, short(2)],
    // A tenth is not exact in binary: 10 * (1 - 0.9) is a little under 1.
    [{ postgres_hits: 10, recall_at_page: 0.9 }, short(1)],
    [{ postgres_hits: 10, recall_at_page: 0.9, pg_late_ids: id(1) }, none],
    // Too many is odd, but leaves no miss out.
    [{ postgres_hits: 10, recall_at_page: 0.9, pg_late_ids: `${id(1)},${id(2)}` }, none],
    [{ postgres_hits: 3, recall_at_page: 2 / 3 }, short(1)],
    [{ postgres_hits: 10, recall_at_page: 1 }, none],
    // A prefix relevance search names none by design, but for one that
    // OpenSearch found nothing for.
    [{ ...three, mode: "prefix" }, none],
    [{ ...pgOnly, mode: "prefix" }, short(10)],
    // Without hits on Postgres' side, or without an answer, nothing is missed.
    ...["both_empty", "os_only", "os_timeout", "os_failed", "pg_failed"].map((outcome) => [
      { outcome, postgres_hits: undefined, recall_at_page: undefined },
      none,
    ]),
    // A line that cannot say how many it missed is no proof of none.
    [{ postgres_hits: undefined }, uncounted],
    [{ recall_at_page: undefined }, uncounted],
    [{ recall_at_page: "0.7" }, uncounted],
    [{ recall_at_page: 1.5 }, uncounted],
    [{ recall_at_page: -0.5 }, uncounted],
    [{ postgres_hits: -1 }, uncounted],
    [{ postgres_hits: 2.5 }, uncounted],
    [{ outcome: undefined }, uncounted],
    [{ mode: "prefix", recall_at_page: undefined }, none],
  ];
  for (const [fields, expected] of cases) {
    const { shapes } = triage([line(fields)], ({ ids }) =>
      answered(ids.map((event_id) => message({ event_id }))),
    );
    const [shape] = Object.values(shapes);
    assert.deepEqual(shape.incomplete, expected, JSON.stringify(fields));
  }
  // Lines add up, each under its own shape.
  const { shapes } = triage(
    [line(three), line(three), line(), line({ ...three, sort: "newest" })],
    neverCalled,
  );
  assert.deepEqual(shapes["fulltext/relevance"].incomplete, {
    ...none,
    short_lines: 2,
    unnamed_ids: 6,
  });
  assert.deepEqual(shapes["fulltext/newest"].incomplete, short(3));
});

test("the outcomes of the searches are counted by shape", () => {
  const outcomes = ["both_hits", "os_failed", "os_failed", "os_timeout", "pg_failed"];
  const { shapes } = triage(
    [
      ...outcomes.map((outcome) => line({ outcome })),
      line({ outcome: "os_failed", sort: "newest" }),
      line({ outcome: "secretword" }),
    ],
    neverCalled,
  );
  assert.deepEqual(shapes["fulltext/relevance"].outcomes, {
    both_hits: 1,
    os_failed: 2,
    os_timeout: 1,
    pg_failed: 1,
    unknown: 1,
  });
  assert.deepEqual(shapes["fulltext/newest"].outcomes, { os_failed: 1 });
});

test("a failed lookup leaves its ids unresolved and is reported", () => {
  const report = triage([line({ pg_unindexed_ids: id(1) })], () => {
    throw new Error("someone@example.org is not allowed");
  });
  assert.equal(report.messages[0].cause, "unresolved");
  assert.equal(report.failures[0].error, "the lookup failed");
});

test("an index that could not answer is a failure, unless it is retired", () => {
  const index = { status: "error", error: "secretword" };
  const report = (index_state) =>
    triage([line({ pg_unindexed_ids: `${id(1)},${id(2)}` })], () =>
      answered([message({ index, postgres: OLD }), message({ index, event_id: id(2) })], {
        index_state,
      }),
    );
  for (const state of ["active", "retiring"]) {
    assert.deepEqual(
      report(state).failures,
      [{ community: COMMUNITY, index: INDEX, error: "the index could not answer" }],
      state,
    );
  }
  // What Postgres said is kept, and a retired index can never answer.
  assert.deepEqual(
    report("retired").messages.map((judged) => judged.cause),
    report("active").messages.map((judged) => judged.cause),
  );
  assert.deepEqual(report("retired").failures, []);
});

test("a line without an index, or with odd values, reaches no command", () => {
  const bad = [
    { index_name: undefined },
    { index_name: "--help" },
    { community: "--help" },
    { searched_at: undefined },
    { pg_late_ids: "--help" },
  ];
  for (const fields of bad) {
    const report = triage([line({ pg_late_ids: id(1), ...fields })], neverCalled);
    assert.deepEqual(report.failures, [], JSON.stringify(fields));
    assert.equal(report.messages[0].cause, "unresolved", JSON.stringify(fields));
  }
});

test("a freshness target that is no number of seconds is refused", () => {
  const script = fileURLToPath(new URL("./triage-search-shadow.mjs", import.meta.url));
  const run = (secs) =>
    spawnSync(process.execPath, [script, "--freshness-secs", secs], {
      input: JSON.stringify(line()),
    }).status;
  assert.equal(run("60"), 0);
  for (const secs of ["Infinity", "0", "-1", "soon"]) assert.equal(run(secs), 2, secs);
});

test("other log lines are counted, not read", () => {
  const text = `${JSON.stringify(line())}\nnot json\n{"message":"other"}\nnull\n\n`;
  const { lines, ignored } = parseLines(text);
  assert.equal(lines.length, 1);
  assert.equal(ignored, 3);
});

test("the command runs the lookup and reports its failure", () => {
  const dir = mkdtempSync(join(tmpdir(), "triage-search-shadow-"));
  try {
    const admin = join(dir, "admin.mjs");
    const lookup = answered([message()]);
    const silent = answered([message({ index: { status: "error", error: "secretword" } })]);
    writeFileSync(
      admin,
      `const args = process.argv.slice(2);
       const wanted = ["in-pod", "search-index", "lookup", "--index=${INDEX}", "${COMMUNITY}", "${id(1)}"];
       if (args[0] === "silent") { console.log(${JSON.stringify(JSON.stringify(silent))}); process.exit(0); }
       if (args[0] === "garbled") { console.log("someone@example.org said secretword"); process.exit(0); }
       if (JSON.stringify(args) !== JSON.stringify(wanted)) {
         console.log("secretword");
         console.error("someone@example.org is not allowed");
         process.exit(3);
       }
       console.log(${JSON.stringify(JSON.stringify(lookup))});`,
    );
    chmodSync(admin, 0o755);
    const run = (first, input = JSON.stringify(line({ pg_unindexed_ids: id(1) }))) =>
      spawnSync(
        process.execPath,
        [
          fileURLToPath(new URL("./triage-search-shadow.mjs", import.meta.url)),
          "--",
          process.execPath,
          admin,
          first,
        ],
        { input, encoding: "utf8" },
      );
    const good = run("in-pod");
    assert.equal(good.status, 0, good.stderr);
    assert.equal(JSON.parse(good.stdout).messages[0].cause, "confirmed_lag");
    // What the command printed may name an operator or quote a message.
    for (const [first, kind] of [
      ["elsewhere", /the lookup exited with 3/],
      ["garbled", /the lookup printed no JSON/],
      ["silent", /the index could not answer/],
    ]) {
      const bad = run(first);
      assert.equal(bad.status, 1);
      assert.equal(JSON.parse(bad.stdout).messages[0].cause, "unresolved");
      for (const output of [bad.stdout, bad.stderr]) {
        assert.match(output, kind);
        assert.doesNotMatch(output, /someone|secretword/);
      }
    }
    // Fewer ids than misses is not "nothing missed" either, and what is named
    // still gets its cause.
    const short = run(
      "in-pod",
      JSON.stringify(line({ pg_unindexed_ids: id(1), postgres_hits: 10, recall_at_page: 0.7 })),
    );
    assert.equal(short.status, 1);
    assert.equal(JSON.parse(short.stdout).messages[0].cause, "confirmed_lag");
    assert.match(short.stderr, /fulltext\/relevance: misses without an id: 2 \(lines: 1\)/);
    const uncounted = run("in-pod", JSON.stringify(line({ recall_at_page: undefined })));
    assert.equal(uncounted.status, 1);
    assert.match(uncounted.stderr, /fulltext\/relevance: lines without a count of misses: 1/);
    // Searches that failed say nothing about misses. Among others that did
    // not, they are only named: their rate has its own gate.
    const failed = ["os_failed", "os_timeout", "pg_failed", "os_failed"]
      .map((outcome) => JSON.stringify(line({ outcome })))
      .join("\n");
    const named = /fulltext\/relevance: .* to compare: os_failed 2, os_timeout 1, pg_failed 1/;
    const none = run("in-pod", failed);
    assert.equal(none.status, 1);
    assert.match(none.stderr, named);
    assert.match(none.stderr, /no search gave an answer to compare/);
    for (const outcome of ["both_hits", "both_empty", "os_only"]) {
      const some = run("in-pod", `${failed}\n${JSON.stringify(line({ outcome }))}`);
      assert.equal(some.status, 0, some.stderr);
      assert.match(some.stderr, named);
    }
    // Lines wrapped by a log exporter, or a fetch that returned nothing, must
    // not read as "nothing missed".
    const wrapped = JSON.stringify({ log: line({ pg_unindexed_ids: id(1) }) });
    for (const input of [wrapped, "", "\n"]) {
      const none = run("in-pod", input);
      assert.equal(none.status, 1);
      assert.match(none.stderr, /no shadow lines were given/);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
