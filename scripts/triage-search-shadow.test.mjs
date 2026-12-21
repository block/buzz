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
  ...fields,
});

/** A live, indexed, current message received 10 seconds before the search. */
const message = ({ postgres, outbox, index, ...rest } = {}) => ({
  event_id: id(1),
  postgres: {
    status: "live",
    received_at: at(-10),
    deleted_at: null,
    latest_edit: null,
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
});

/** The cause given to id 1 in `list`, when a lookup 10 minutes after the
 * search answers `found`. */
function causeOf(list, found = message(), { answer = {}, fields = {} } = {}) {
  const lookup = {
    index: INDEX,
    index_state: "active",
    checked_at: at(600),
    messages: [found],
    ...answer,
  };
  const report = triage([line({ [list]: id(1), ...fields })], () => lookup);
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
  }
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
  for (const list of ["pg_unindexed_ids", "pg_late_ids", "pg_unmatched_ids", "pg_only_ids"]) {
    const fields = list === "pg_only_ids" ? { pg_only_check: "failed" } : {};
    assert.equal(causeOf(list, message({ index }), { fields }), "unresolved", list);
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
});

test("a filter mismatch stays one after its field is repaired", () => {
  const still = message({ index: { status: "present", stale_fields: ["author_owner"] } });
  const lookup = { index_state: "active", checked_at: at(600), messages: [still] };
  const [judged] = triage([line({ pg_filter_mismatch_ids: id(1) })], () => lookup).messages;
  assert.equal(judged.cause, "stale_filter_field");
  assert.match(judged.reason, /author_owner/);
  assert.equal(causeOf("pg_filter_mismatch_ids", message()), "stale_filter_field");
});

test("an unmatched message is edited, or inferred to differ by text", () => {
  const cases = [
    [message(), "text_difference"],
    [message({ postgres: editedAt(-60) }), "edited"],
    [message({ postgres: editedAt(60) }), "unresolved"],
    // The index may still hold the text from before the edit.
    [message({ postgres: editedAt(-60), outbox: { pending: true } }), "unresolved"],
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
    [message({ index: { status: "present", stale_fields: ["channel"] } }), "stale_filter_field"],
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
    () => ({ index_state: "active", checked_at: at(4000), messages: [message()] }),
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
    ({ community, index }) => ({
      index_state: "active",
      checked_at: at(600),
      messages: [
        community === other
          ? message({ index: MISSING })
          : index === g2
            ? message({ outbox: { parked: true } })
            : message(),
      ],
    }),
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

  const answer = { index_state: "active", checked_at: at(600) };
  const report = triage(many({}), ({ ids }) => ({
    ...answer,
    messages: ids.map((event_id) => message({ event_id })),
  }));
  assert.deepEqual(report.shapes["fulltext/relevance"], {
    comparisons: SAMPLE + 5,
    checks: { ok: SAMPLE + 5 },
    missed: { unmatched: { text_difference: SAMPLE, not_sampled: 5 } },
  });
});

test("a failed lookup leaves its ids unresolved and is reported", () => {
  const report = triage([line({ pg_unindexed_ids: id(1) })], () => {
    throw new Error("refused");
  });
  assert.equal(report.messages[0].cause, "unresolved");
  assert.equal(report.failures[0].error, "refused");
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
    const lookup = { index_state: "active", checked_at: at(600), messages: [message()] };
    writeFileSync(
      admin,
      `const args = process.argv.slice(2);
       const wanted = ["in-pod", "search-index", "lookup", "--index=${INDEX}", "${COMMUNITY}", "${id(1)}"];
       if (JSON.stringify(args) !== JSON.stringify(wanted)) { console.error("refused: " + args); process.exit(1); }
       console.log(${JSON.stringify(JSON.stringify(lookup))});`,
    );
    chmodSync(admin, 0o755);
    const run = (first) =>
      spawnSync(
        process.execPath,
        [
          fileURLToPath(new URL("./triage-search-shadow.mjs", import.meta.url)),
          "--",
          process.execPath,
          admin,
          first,
        ],
        { input: JSON.stringify(line({ pg_unindexed_ids: id(1) })), encoding: "utf8" },
      );
    const good = run("in-pod");
    assert.equal(good.status, 0, good.stderr);
    assert.equal(JSON.parse(good.stdout).messages[0].cause, "confirmed_lag");
    const bad = run("elsewhere");
    assert.equal(bad.status, 1);
    assert.match(bad.stderr, /refused/);
    assert.equal(JSON.parse(bad.stdout).messages[0].cause, "unresolved");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
