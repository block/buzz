import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test, { after } from "node:test";
import { annotations, mergeReviews, renderSummary, reviewReport } from "./schema-plan.mjs";

const root = "/work/buzz";
const script = path.join(import.meta.dirname, "schema-plan.mjs");

// The fixtures below are trimmed from reports pg-sprite v0.5.11 printed for
// edits to Buzz's schema/.

function report(files, extra = {}) {
  return { format_version: 1, directory: `${root}/schema`, files, ...extra };
}

function tableFile(name, statements, advisories = []) {
  return {
    path: `${root}/schema/tables/public/${name}.sql`,
    kind: "table",
    outcome: statements.some((s) => s.disposition !== "execute") ? "refused" : statements.length ? "changes" : "no_changes",
    result: { schema: "public", table: name, statements, advisories },
  };
}

const addColumn = {
  sql: "ALTER TABLE public.channels ADD COLUMN slow_mode_seconds int DEFAULT 0 NOT NULL",
  kind: "add-column",
  destructive: false,
  route: "native",
  disposition: "execute",
  decisions: [{ operation: "ADD COLUMN slow_mode_seconds", route: "native", reason: "fast-default" }],
  exec_sql: ["ALTER TABLE public.channels ADD COLUMN slow_mode_seconds int DEFAULT 0 NOT NULL"],
};

const addForeignKey = {
  sql: "ALTER TABLE public.channel_members ADD CONSTRAINT fk FOREIGN KEY (channel_id) REFERENCES public.channels (id)",
  kind: "add-foreign-key",
  destructive: false,
  route: "native",
  disposition: "execute",
  decisions: [{ operation: "ADD CONSTRAINT fk", route: "native", reason: "safer-idiom" }],
  exec_sql: [
    "ALTER TABLE public.channel_members ADD CONSTRAINT fk FOREIGN KEY (channel_id) REFERENCES public.channels (id) NOT VALID",
    'ALTER TABLE "public"."channel_members" VALIDATE CONSTRAINT "fk"',
  ],
};

const dropColumn = {
  sql: "ALTER TABLE public.channels DROP canvas",
  kind: "drop-column",
  drops: { kind: "column", name: "canvas", definition: "attnum 7: text" },
  destructive: true,
  route: "native",
  disposition: "execute",
  decisions: [{ operation: "DROP COLUMN canvas", destructive: true, route: "native", reason: "metadata-only" }],
  exec_sql: ["ALTER TABLE public.channels DROP canvas"],
};

const retype = {
  sql: "ALTER TABLE public.channels ALTER COLUMN max_members TYPE bigint",
  kind: "alter-type",
  destructive: false,
  route: "copy-and-swap",
  disposition: "execute",
  decisions: [{ operation: "ALTER COLUMN max_members TYPE int8", route: "copy-and-swap", reason: "type-rewrite" }],
};

const setExpression = {
  sql: "ALTER TABLE public.events ALTER COLUMN search_tsv SET EXPRESSION AS (to_tsvector('simple', content))",
  kind: "set-generated-expression",
  destructive: false,
  route: "refuse",
  disposition: "refuse",
  reason: "unsupported-statement",
  class: "capability-boundary",
  decisions: [{ operation: "unrecognized operation", route: "refuse", reason: "unsupported-operation" }],
};

const functionInTableFile = {
  path: `${root}/schema/tables/public/channel_pins.sql`,
  kind: "unsupported",
  outcome: "refused",
  result: {
    outcome: "refused",
    reason: "unsupported-statement",
    class: "no-online-safety-problem",
    owner: "direct-operator",
    statement: "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    detail: "a desired file holds one CREATE TABLE, its indexes, and its row security; nothing was planned or executed",
  },
};

const review = (r, exitCode = 0) => reviewReport(r, { exitCode, root });
const files = (findings) => findings.map((f) => f.file);
const titled = (findings) => findings.map((f) => [f.file, f.title, f.message]);

test("a PR that changes nothing passes with an empty plan", () => {
  const got = review(report([tableFile("channels", [])], { summary: { files: 1, no_changes: 1 } }));
  assert.deepEqual(got, { errors: [], warnings: [], rows: [], serverVersion: null });
  const summary = renderSummary(got, { pgSpriteVersion: "v0.5.11", baseRef: "main" });
  assert.match(summary, /^## pg-sprite plan\n\npg-sprite v0\.5\.11 · planned from `main` · plan only, nothing ran\n/);
  assert.match(summary, /\n✅ \*\*No database change\.\*\*/);
  assert.doesNotMatch(summary, /### Plan/);
});

test("an online change passes and is shown as written", () => {
  const got = review(report([tableFile("channels", [addColumn])]));
  assert.deepEqual(got.errors, []);
  assert.deepEqual(got.warnings, []);
  assert.deepEqual(got.rows, [
    {
      file: "schema/tables/public/channels.sql",
      sql: addColumn.sql,
      verdict: "Online as written",
      why: "PostgreSQL stores the default once: no row is rewritten.",
      exec: [],
    },
  ]);
  const summary = renderSummary(got);
  assert.match(summary, /\n✅ \*\*Every statement runs online\.\*\* 1 statement planned\.\n/);
  assert.match(
    summary,
    /\| `tables\/public\/channels\.sql` \| `ALTER TABLE public\.channels ADD COLUMN slow_mode_seconds int DEFAULT 0 NOT NULL` \| \*\*Online as written\*\*<br>PostgreSQL stores the default once: no row is rewritten\. \|/,
  );
});

test("a change pg-sprite runs in a safer form shows both forms", () => {
  const got = review(report([tableFile("channel_members", [addForeignKey])]));
  assert.deepEqual(got.errors, []);
  assert.equal(got.rows[0].verdict, "Online in a safer form");
  assert.deepEqual(got.rows[0].exec, addForeignKey.exec_sql);
  const summary = renderSummary(got);
  assert.match(summary, /\*\*Online in a safer form\*\*<br>As written it blocks writes while it runs\.<br>pg-sprite runs instead:<br>1\. `.*NOT VALID`<br>2\. `ALTER TABLE "public"\."channel_members" VALIDATE CONSTRAINT "fk"` \|/);
});

test("a type change that rewrites the table fails under Rule 6", () => {
  const got = review(report([tableFile("channels", [retype])]));
  assert.deepEqual(files(got.errors), ["schema/tables/public/channels.sql"]);
  assert.deepEqual(titled(got.errors), [[
    "schema/tables/public/channels.sql",
    "Rule 6: rewrites the table",
    "`ALTER COLUMN max_members TYPE int8` rewrites every row of `public.channels`. Use the expand and contract steps in docs/database.md instead.",
  ]]);
  assert.equal(got.rows[0].verdict, "Rewrites the table");
  const summary = renderSummary(got);
  assert.match(summary, /\n❌ \*\*Fails\.\*\* Fix the finding below before this PR merges\./);
  assert.match(summary, /### Fails the check\n\n\*\*Rule 6: rewrites the table\*\* · `schema\/tables\/public\/channels\.sql`  \n`ALTER COLUMN/);
});

test("a drop passes with a Rule 5 warning", () => {
  const got = review(report([tableFile("channels", [dropColumn])]));
  assert.deepEqual(got.errors, []);
  assert.deepEqual(titled(got.warnings), [[
    "schema/tables/public/channels.sql",
    "Drop needs a contract step",
    "`DROP COLUMN canvas` deletes data from `public.channels`. Ship it only after no running release reads it (Rule 5).",
  ]]);
  assert.equal(got.rows[0].verdict, "Drops data");
  assert.match(renderSummary(got), /\n⚠️ \*\*Passes with 1 warning\.\*\* It needs a reviewed step before it ships\./);
});

test("a change pg-sprite cannot run online yet passes with a warning", () => {
  const got = review(report([tableFile("events", [setExpression])]), 2);
  assert.deepEqual(got.errors, []);
  assert.deepEqual(files(got.warnings), ["schema/tables/public/events.sql"]);
  assert.equal(got.warnings[0].title, "pg-sprite cannot run this online yet");
  assert.equal(
    got.warnings[0].message,
    "`set-generated-expression` on `public.events` needs a separately reviewed procedure, and the PR must name it (Rule 6, `unsupported-statement`).",
  );
  assert.equal(got.rows[0].verdict, "Refused");
});

test("a statement pg-sprite leaves to an operator passes with a warning", () => {
  const got = review(report([functionInTableFile]), 2);
  assert.deepEqual(got.errors, []);
  assert.deepEqual(titled(got.warnings), [[
    "schema/tables/public/channel_pins.sql",
    "Runs outside pg-sprite",
    "pg-sprite does not plan this file. An operator runs it by hand (`unsupported-statement`). A desired file holds one CREATE TABLE, its indexes, and its row security; nothing was planned or executed.",
  ]]);
  assert.deepEqual(got.rows, []);
});

test("refusals pg-sprite will not lift fail the check", () => {
  for (const cls of ["by-design", "environmental", "invariant-violation", "project-rule"]) {
    const statement = { ...setExpression, class: cls };
    const got = review(report([tableFile("events", [statement])]), 2);
    assert.deepEqual(files(got.errors), ["schema/tables/public/events.sql"], cls);
    assert.deepEqual(got.warnings, [], cls);
  }
});

test("a statement that blocks as written fails under Rule 6 and names pg-sprite's steps", () => {
  const addUniqueColumn = {
    sql: "ALTER TABLE public.channels ADD COLUMN slug text UNIQUE",
    kind: "add-column",
    destructive: false,
    route: "native",
    disposition: "rewrite-required",
    decisions: [{ operation: "ADD COLUMN slug", route: "native", reason: "safer-idiom" }],
    guidance: "add-column-then-constraint",
  };
  const got = review(report([tableFile("channels", [addUniqueColumn])]), 2);
  assert.deepEqual(titled(got.errors), [[
    "schema/tables/public/channels.sql",
    "Rule 6: blocks writes as written",
    "`add-column` on `public.channels` blocks writes while it runs, and pg-sprite has no online form it can run instead. Split it into the online steps pg-sprite calls `add-column-then-constraint`: https://github.com/block/pg-sprite/blob/main/docs/suggest-report.md#add-column-then-constraint",
  ]]);
  assert.deepEqual(got.warnings, []);
  assert.deepEqual(got.rows[0], {
    file: "schema/tables/public/channels.sql",
    sql: addUniqueColumn.sql,
    verdict: "Blocks as written",
    why: "As written it blocks writes while it runs.",
    exec: [],
  });
  const { guidance, ...noGuidance } = addUniqueColumn;
  assert.match(review(report([tableFile("channels", [noGuidance])]), 2).errors[0].message, /Split it into online steps by hand\.$/);
});

test("a rewrite pg-sprite cannot run yet fails under Rule 6", () => {
  const volatileDefault = {
    sql: "ALTER TABLE public.channels ADD COLUMN joined timestamptz DEFAULT clock_timestamp()",
    kind: "add-column",
    destructive: false,
    route: "copy-and-swap",
    disposition: "unavailable",
    decisions: [{ operation: "ADD COLUMN joined", route: "copy-and-swap", reason: "volatile-default" }],
  };
  const got = review(report([tableFile("channels", [volatileDefault])]), 2);
  assert.deepEqual(titled(got.errors), [[
    "schema/tables/public/channels.sql",
    "Rule 6: rewrites the table",
    "`ADD COLUMN joined` rewrites every row of `public.channels`, and pg-sprite cannot run it online yet. Use the expand and contract steps in docs/database.md instead.",
  ]]);
  assert.equal(got.rows[0].verdict, "Rewrites the table");
  assert.equal(got.rows[0].why, "PostgreSQL computes the default for every row.");
});

test("a refused file with no refused statement fails closed", () => {
  const got = review(report([{ ...tableFile("channels", [addColumn]), outcome: "refused" }]), 2);
  assert.deepEqual(
    titled(got.errors),
    [["schema/tables/public/channels.sql", "Plan incomplete", 'pg-sprite refused this file, and this check found no refused statement in it. Its log is in the "Plan" step.']],
  );
});

test("exit 2 with no refused file fails closed", () => {
  const got = review(report([tableFile("channels", [addColumn])]), 2);
  assert.deepEqual(
    got.errors.map((e) => e.message),
    ['pg-sprite exited 2, which means it refused a file, and the plan names no refused file. Its log is in the "Plan" step.'],
  );
});

test("a removed enum label and a removed table are warnings", () => {
  const enumFile = {
    path: `${root}/schema/types/approval_status.sql`,
    kind: "enum_type",
    outcome: "no_changes",
    result: { schema: "public", type: "approval_status", statements: [], advisories: [{ kind: "enum-label-kept", label: "expired" }] },
  };
  const got = review(report([enumFile], { source_only: ["table audit"] }));
  assert.deepEqual(got.errors, []);
  assert.deepEqual(
    got.warnings.map((w) => w.message),
    [
      "`public.approval_status` keeps label `expired`, because PostgreSQL cannot drop a label from an enum type.",
      "`table audit` is gone from schema/, and the plan drops nothing for it. Drop it in a contract step of its own (Rule 5).",
    ],
  );
});

test("a failed run fails the check", () => {
  const errored = { path: `${root}/schema/tables/public/channels.sql`, kind: "table", outcome: "error", error: "parse: syntax error at or near \"TABEL\"" };
  assert.deepEqual(
    review(report([errored]), 1).errors.map((e) => e.message),
    [
      'pg-sprite exited 1. Its log is in the "Plan" step.',
      'Parse: syntax error at or near "TABEL".',
    ],
  );
  assert.equal(review(null, 1).errors.length, 2);
  assert.equal(review(report([]), 3).errors.length, 1);
});

test("anything the check does not know fails it", () => {
  const unknownRoute = { ...addColumn, route: "teleport" };
  const unknownClass = { ...setExpression, class: "brand-new" };
  const unknownOutcome = { ...tableFile("channels", []), outcome: "maybe" };
  const unknownDisposition = { ...addColumn, disposition: "later" };
  const { disposition, ...noDisposition } = addColumn;
  assert.equal(review(report([tableFile("channels", [unknownRoute])])).errors.length, 1);
  assert.deepEqual(titled(review(report([tableFile("channels", [unknownDisposition])]), 2).errors), [[
    "schema/tables/public/channels.sql",
    "Unknown to this check",
    'pg-sprite gave `add-column` on `public.channels` disposition "later", which this check does not know.',
  ]]);
  assert.equal(review(report([tableFile("channels", [noDisposition])]), 2).errors.length, 1);
  assert.equal(review(report([tableFile("events", [unknownClass])]), 2).errors.length, 1);
  assert.equal(review(report([unknownOutcome])).errors.length, 1);
  assert.equal(review({ ...report([]), format_version: 2 }).errors.length, 1);
});

test("annotations name the file and escape the message", () => {
  const got = annotations({
    errors: [{ file: "schema/tables/public/a,b.sql", title: "Rule 6: rewrites", message: "50% done\nnext" }],
    warnings: [{ file: null, title: "Removed", message: "no file" }],
  });
  assert.deepEqual(got, [
    "::error file=schema/tables/public/a%2Cb.sql,title=Rule 6%3A rewrites::50%25 done%0Anext",
    "::warning title=Removed::no file",
  ]);
});

const dir = realpathSync(mkdtempSync(path.join(tmpdir(), "schema-plan-")));
after(() => rmSync(dir, { recursive: true, force: true }));

test("the command writes the summary and exits 1 on a failure", () => {
  const reportPath = path.join(dir, "plan.json");
  const summaryPath = path.join(dir, "summary.md");
  // The command reads paths relative to the directory it runs in.
  const planned = JSON.stringify(report([tableFile("channels", [retype])])).replaceAll(root, dir);
  writeFileSync(reportPath, planned);
  writeFileSync(summaryPath, "");
  const run = spawnSync(process.execPath, [script, reportPath, "0"], {
    cwd: dir,
    encoding: "utf8",
    env: { ...process.env, GITHUB_STEP_SUMMARY: summaryPath, PG_SPRITE_VERSION: "v0.5.11", GITHUB_BASE_REF: "main" },
  });
  assert.equal(run.status, 1, run.stderr);
  assert.match(run.stdout, /^::error file=schema\/tables\/public\/channels\.sql,title=Rule 6%3A rewrites the table::`ALTER COLUMN/m);
  assert.match(readFileSync(summaryPath, "utf8"), /### Fails the check/);
  assert.match(readFileSync(summaryPath, "utf8"), /^pg-sprite v0\.5\.11 · planned from `main` ·/m);
});

test("the command reviews each schema directory's report in one summary", () => {
  const gatewayRoot = `${root}/crates/buzz-push-gateway/schema`;
  const gatewayFile = { ...tableFile("devices", [dropColumn]), path: `${gatewayRoot}/tables/public/devices.sql` };
  const reports = [
    [report([tableFile("channels", [addColumn])]), "0"],
    [{ format_version: 1, directory: gatewayRoot, files: [gatewayFile] }, "0"],
  ].map(([planned, exit], i) => {
    const reportPath = path.join(dir, `plan-${i}.json`);
    writeFileSync(reportPath, JSON.stringify(planned).replaceAll(root, dir));
    return [reportPath, exit];
  });
  const env = { ...process.env };
  delete env.GITHUB_STEP_SUMMARY;
  const run = spawnSync(process.execPath, [script, ...reports.flat()], { cwd: dir, encoding: "utf8", env });
  assert.equal(run.status, 0, run.stderr);
  assert.match(run.stdout, /\n⚠️ \*\*Passes with 1 warning\.\*\*/);
  assert.match(run.stdout, /\| `tables\/public\/channels\.sql` \|/);
  assert.match(run.stdout, /\| `crates\/buzz-push-gateway\/schema\/tables\/public\/devices\.sql` \|/);
  assert.match(run.stdout, /^::warning file=crates\/buzz-push-gateway\/schema\/tables\/public\/devices\.sql,title=Drop needs a contract step::/m);
  assert.equal(spawnSync(process.execPath, [script, reports[0][0]], { encoding: "utf8", env }).status, 2);
});

test("merged reviews keep every finding and the first server version", () => {
  const merged = mergeReviews([
    { errors: [{ title: "a" }], warnings: [], rows: [{ sql: "x" }], serverVersion: null },
    { errors: [], warnings: [{ title: "b" }], rows: [{ sql: "y" }], serverVersion: "17.5" },
  ]);
  assert.deepEqual(merged, { errors: [{ title: "a" }], warnings: [{ title: "b" }], rows: [{ sql: "x" }, { sql: "y" }], serverVersion: "17.5" });
});

test("the command fails closed on a report it cannot read", () => {
  // The summary goes to stdout here, never to the job summary of the run
  // that executes these tests.
  const env = { ...process.env };
  delete env.GITHUB_STEP_SUMMARY;
  const run = spawnSync(process.execPath, [script, path.join(dir, "missing.json"), "0"], { encoding: "utf8", env });
  assert.equal(run.status, 1);
  assert.match(run.stdout, /✅|❌/u);
  assert.match(run.stdout, /\*\*No plan\*\*  \npg-sprite printed no plan\./);
});

test("a table cell keeps a pipe in the SQL inside its cell", () => {
  const concat = { ...addColumn, sql: "ALTER TABLE public.channels ADD COLUMN label text DEFAULT 'a' || 'b'", exec_sql: undefined };
  concat.exec_sql = [concat.sql];
  const summary = renderSummary(review(report([tableFile("channels", [concat])])));
  assert.match(summary, /DEFAULT 'a' \\\|\\\| 'b'`/);
});

test("a new table and a new enum label say what they lock", () => {
  const createTable = { ...addColumn, sql: "CREATE TABLE public.pins (id bigint PRIMARY KEY)", kind: "create-table", decisions: [{ operation: "CREATE TABLE", route: "native", reason: "metadata-only" }] };
  createTable.exec_sql = [createTable.sql];
  const got = review(report([tableFile("pins", [createTable])]));
  assert.equal(got.rows[0].why, "A new table locks nothing that exists.");
  const addValue = { ...addColumn, sql: "ALTER TYPE public.channel_type ADD VALUE 'voice'", kind: "add-enum-value", decisions: [{ operation: "ADD VALUE voice", route: "native", reason: "metadata-only" }] };
  addValue.exec_sql = [addValue.sql];
  const enumFile = { path: `${root}/schema/types/channel_type.sql`, kind: "enum_type", outcome: "changes", result: { schema: "public", type: "channel_type", statements: [addValue] } };
  assert.equal(review(report([enumFile])).rows[0].why, "A new enum label locks no table.");
});
