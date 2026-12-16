import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test, { after } from "node:test";
import { annotations, renderSummary, reviewReport } from "./schema-plan.mjs";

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
    outcome: statements.some((s) => s.route === "refuse") ? "refused" : statements.length ? "changes" : "no_changes",
    result: { schema: "public", table: name, statements, advisories },
  };
}

const addColumn = {
  sql: "ALTER TABLE public.channels ADD COLUMN slow_mode_seconds int DEFAULT 0 NOT NULL",
  kind: "add-column",
  destructive: false,
  route: "native",
  decisions: [{ operation: "ADD COLUMN slow_mode_seconds", route: "native", reason: "fast-default" }],
  exec_sql: ["ALTER TABLE public.channels ADD COLUMN slow_mode_seconds int DEFAULT 0 NOT NULL"],
};

const addForeignKey = {
  sql: "ALTER TABLE public.channel_members ADD CONSTRAINT fk FOREIGN KEY (channel_id) REFERENCES public.channels (id)",
  kind: "add-foreign-key",
  destructive: false,
  route: "native",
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
  decisions: [{ operation: "DROP COLUMN canvas", destructive: true, route: "native", reason: "metadata-only" }],
  exec_sql: ["ALTER TABLE public.channels DROP canvas"],
};

const retype = {
  sql: "ALTER TABLE public.channels ALTER COLUMN max_members TYPE bigint",
  kind: "alter-type",
  destructive: false,
  route: "copy-and-swap",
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

test("a PR that changes nothing passes with an empty plan", () => {
  const got = review(report([tableFile("channels", [])], { summary: { files: 1, no_changes: 1 } }));
  assert.deepEqual(got, { errors: [], warnings: [], files: [] });
  assert.match(renderSummary(got), /pg-sprite plans no change to the database for this PR\./);
});

test("an online change passes and is shown as written", () => {
  const got = review(report([tableFile("channels", [addColumn])]));
  assert.deepEqual(got.errors, []);
  assert.deepEqual(got.warnings, []);
  assert.deepEqual(got.files, [
    {
      file: "schema/tables/public/channels.sql",
      target: "public.channels",
      statements: [{ sql: addColumn.sql, runs: "as written", exec: [] }],
    },
  ]);
  assert.match(renderSummary(got), /Runs as written:\n\n```sql\nALTER TABLE public\.channels ADD COLUMN slow_mode_seconds/);
});

test("a change pg-sprite runs in a safer form shows both forms", () => {
  const got = review(report([tableFile("channel_members", [addForeignKey])]));
  assert.deepEqual(got.errors, []);
  assert.deepEqual(got.files[0].statements[0], {
    sql: addForeignKey.sql,
    runs: "rewritten",
    exec: addForeignKey.exec_sql,
  });
  const summary = renderSummary(got);
  assert.match(summary, /Runs in a safer form:/);
  assert.match(summary, /pg-sprite runs it as:\n\n```sql\n.*NOT VALID;\nALTER TABLE "public"\."channel_members" VALIDATE CONSTRAINT "fk";\n```/);
});

test("a type change that rewrites the table fails under Rule 6", () => {
  const got = review(report([tableFile("channels", [retype])]));
  assert.deepEqual(files(got.errors), ["schema/tables/public/channels.sql"]);
  assert.equal(
    got.errors[0].message,
    "Rule 6: `ALTER COLUMN max_members TYPE int8` rewrites `public.channels`. Use the expand and contract steps in docs/database.md instead.",
  );
  assert.equal(got.files[0].statements[0].runs, "background copy");
});

test("a drop passes with a Rule 5 warning", () => {
  const got = review(report([tableFile("channels", [dropColumn])]));
  assert.deepEqual(got.errors, []);
  assert.equal(
    got.warnings[0].message,
    "Rule 5: `DROP COLUMN canvas` drops data from `public.channels`. Ship it only as a contract step, after no running release reads it.",
  );
});

test("a change pg-sprite cannot run online yet passes with a warning", () => {
  const got = review(report([tableFile("events", [setExpression])]), 2);
  assert.deepEqual(got.errors, []);
  assert.deepEqual(files(got.warnings), ["schema/tables/public/events.sql"]);
  assert.match(got.warnings[0].message, /^pg-sprite cannot run `set-generated-expression` on `public\.events` online yet \(unsupported-statement\)\. Rule 6 needs a separately reviewed procedure/);
  assert.equal(got.files[0].statements[0].runs, "refused");
});

test("a statement pg-sprite leaves to an operator passes with a warning", () => {
  const got = review(report([functionInTableFile]), 2);
  assert.deepEqual(got.errors, []);
  assert.equal(
    got.warnings[0].message,
    "pg-sprite does not plan this file. An operator runs it by hand (unsupported-statement). A desired file holds one CREATE TABLE, its indexes, and its row security; nothing was planned or executed.",
  );
  assert.deepEqual(got.files, []);
});

test("refusals pg-sprite will not lift fail the check", () => {
  for (const cls of ["by-design", "environmental", "invariant-violation", "project-rule"]) {
    const statement = { ...setExpression, class: cls };
    const got = review(report([tableFile("events", [statement])]), 2);
    assert.deepEqual(files(got.errors), ["schema/tables/public/events.sql"], cls);
    assert.deepEqual(got.warnings, [], cls);
  }
});

test("a foreign key the run refuses fails the check with Rule 2", () => {
  const statement = {
    sql: "CREATE TABLE public.kids (id bigint PRIMARY KEY, parent_id bigint REFERENCES public.parents (id))",
    kind: "create-table",
    destructive: false,
    route: "native",
    disposition: "refuse",
    reason: "foreign-key-refused",
    class: "project-rule",
  };
  const got = review(report([{ ...tableFile("kids", [statement]), outcome: "refused" }]), 2);
  assert.deepEqual(
    got.errors.map((e) => [e.file, e.message]),
    [[
      "schema/tables/public/kids.sql",
      "pg-sprite refused `create-table` on `public.kids` because it adds a foreign key. Buzz keeps foreign keys out of the database (Rule 2). Remove the foreign key and check the reference in the application transaction.",
    ]],
  );
  assert.deepEqual(got.warnings, []);
});

test("a refused file with no refused statement fails closed", () => {
  const got = review(report([{ ...tableFile("channels", [addColumn]), outcome: "refused" }]), 2);
  assert.deepEqual(
    got.errors.map((e) => [e.file, e.message]),
    [["schema/tables/public/channels.sql", 'pg-sprite refused this file, and this check found no refused statement in it. Its log is in the "Plan" step.']],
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
      "The plan keeps label `expired` in `public.approval_status`, because PostgreSQL cannot drop a label from an enum type.",
      "`table audit` is in the base branch's schema/ and not in this one. The plan drops nothing for it. A drop is a contract step (Rule 5) and needs a reviewed step of its own.",
    ],
  );
});

test("a failed run fails the check", () => {
  const errored = { path: `${root}/schema/tables/public/channels.sql`, kind: "table", outcome: "error", error: "parse: syntax error at or near \"TABEL\"" };
  assert.deepEqual(
    review(report([errored]), 1).errors.map((e) => e.message),
    [
      'pg-sprite exited 1, so the plan is incomplete. Its log is in the "Plan" step.',
      'pg-sprite could not plan this file: parse: syntax error at or near "TABEL".',
    ],
  );
  assert.equal(review(null, 1).errors.length, 2);
  assert.equal(review(report([]), 3).errors.length, 1);
});

test("anything the check does not know fails it", () => {
  const unknownRoute = { ...addColumn, route: "teleport" };
  const unknownClass = { ...setExpression, class: "brand-new" };
  const unknownOutcome = { ...tableFile("channels", []), outcome: "maybe" };
  assert.equal(review(report([tableFile("channels", [unknownRoute])])).errors.length, 1);
  assert.equal(review(report([tableFile("events", [unknownClass])]), 2).errors.length, 1);
  assert.equal(review(report([unknownOutcome])).errors.length, 1);
  assert.equal(review({ ...report([]), format_version: 2 }).errors.length, 1);
});

test("annotations name the file and escape the message", () => {
  const got = annotations({
    errors: [{ file: "schema/tables/public/a,b.sql", message: "50% done\nnext" }],
    warnings: [{ file: null, message: "no file" }],
  });
  assert.deepEqual(got, ["::error file=schema/tables/public/a%2Cb.sql::50%25 done%0Anext", "::warning::no file"]);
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
    env: { ...process.env, GITHUB_STEP_SUMMARY: summaryPath },
  });
  assert.equal(run.status, 1, run.stderr);
  assert.match(run.stdout, /^::error file=schema\/tables\/public\/channels\.sql::Rule 6:/m);
  assert.match(readFileSync(summaryPath, "utf8"), /### Fails the check/);
});

test("the command fails closed on a report it cannot read", () => {
  const run = spawnSync(process.execPath, [script, path.join(dir, "missing.json"), "0"], { encoding: "utf8" });
  assert.equal(run.status, 1);
  assert.match(run.stdout, /pg-sprite printed no plan/);
});
