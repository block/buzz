#!/usr/bin/env node
// =============================================================================
// schema-plan.mjs — review the plan pg-sprite makes for a schema change
// =============================================================================
// The pg-sprite plan job in ci.yml runs, for each declarative schema
// directory (schema/ and each gateway's),
//
//   pg-sprite diff --source-dir base/<dir> --target-dir <dir> --json
//
// which loads the base branch's schema into a scratch PostgreSQL and plans,
// file by file, what it would run to reach this branch's schema. This script
// reads those reports, writes the plan to the job summary, and annotates each
// file that needs attention:
//
//   error    the change breaks docs/database.md, or the run itself failed.
//            Rule 5: a rename the running release still reads, and a NOT
//            NULL column added with no default. Rule 6: a change that
//            rewrites a table (pg-sprite's background copy route, or a
//            refusal for a rewrite, whether or not pg-sprite can run it
//            yet), a change that blocks writes as written and has no online
//            form pg-sprite can run, and a refusal pg-sprite will never lift.
//   warning  the change is allowed but needs a reviewed step of its own:
//            a drop (a contract step under Rule 5), a table removed from
//            schema/ (the plan drops nothing for it), a change pg-sprite
//            cannot run online yet or an index or attach on a partitioned
//            table (Rule 6 wants a reviewed procedure), a statement it
//            leaves to an operator, or a live object the plan leaves as it
//            is.
//
// pg-sprite plans against the base schema in an empty scratch database, so
// it cannot see a refusal that depends on a table's rows. The NOT NULL
// check below stands in for that one.
//
// Rules 1, 2 and 4 (no triggers, functions or foreign keys, and the schema/
// layout) are `just migration-lint`'s job, so this script does not repeat
// them. Anything it does not recognize fails the check: a new pg-sprite
// route, disposition, outcome or refusal class needs a decision here first.
//
// Usage: node scripts/schema-plan.mjs <report.json> <pg-sprite exit code>...
// =============================================================================

import { appendFileSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const FORMAT_VERSION = 1;

// pg-sprite exits 0 when every file planned, 2 when some file was refused,
// and 1 when some file failed or the run could not start.
const EXIT_PLANNED = 0;
const EXIT_REFUSED = 2;

// Refusal classes pg-sprite reports, and whether one fails this check.
const REFUSAL_CLASSES = {
  // No safe online route is implemented yet.
  "capability-boundary": "warning",
  // Safe, but someone other than pg-sprite runs it.
  "no-online-safety-problem": "warning",
  // A form pg-sprite will never run.
  "by-design": "error",
  // The run's environment stopped it, so nothing was planned.
  environmental: "error",
  // pg-sprite found its own state incoherent.
  "invariant-violation": "error",
};

// A refusal for one of these is a rewrite or a write-blocking change, which
// Rule 6 forbids whatever its class: pg-sprite refuses a persistence or
// collation change with `not-native-safe-rewrite-required`, and a changed
// stored generated expression recomputes every row under an exclusive lock.
const REWRITE_REFUSAL_REASONS = new Set(["not-native-safe-rewrite-required"]);
const REWRITE_REFUSAL_KINDS = new Set(["set-generated-expression"]);

// How pg-sprite runs work on a partitioned table that docs/database.md
// keeps outside the out-of-band envelope: an index or key built on a
// partitioned parent, and a partition attached to a live parent.
const PARTITIONED_EXECUTIONS = new Set(["partitioned-index-build", "partitioned-key-build", "online-attach"]);

// Who pg-sprite says runs work it does not plan, as a sentence for the summary.
const OWNERS = {
  "data-change-runner": "It runs as a backfill (Rule 3)",
  "declarative-front-door": "The tool that applies schema/ runs it",
  "direct-operator": "An operator runs it by hand",
  provisioning: "Access and replication provisioning runs it",
};

const KNOWN_OUTCOMES = new Set(["changes", "no_changes", "refused", "error"]);
const KNOWN_ROUTES = new Set(["native", "copy-and-swap", "refuse"]);

// What pg-sprite would do with each statement. Only `execute` runs: pg-sprite
// exits 2 when any statement carries another, and its plan-report contract
// says a consumer refuses a disposition it does not know.
//
//   rewrite-required  blocks writes as written, and pg-sprite built no
//                     online form; `guidance` names the manual steps.
//   unavailable       routed to the copy-and-swap rewrite, which pg-sprite
//                     cannot run for this operation yet.
//   refuse            refused; `class` says whether pg-sprite will lift it.
const KNOWN_DISPOSITIONS = new Set(["execute", "rewrite-required", "unavailable", "refuse"]);

// Where pg-sprite documents each `guidance` code, by its heading's anchor,
// at the release bin/ pins. schema-plan.test.mjs fails when the two differ.
export const PG_SPRITE_RELEASE = "v0.5.11";
const GUIDANCE_DOCS = `https://github.com/block/pg-sprite/blob/${PG_SPRITE_RELEASE}/docs/suggest-report.md`;

// reviewReport classifies a parsed pg-sprite directory report. `root` is the
// checkout the report's paths are made relative to. Each finding carries a
// short title, which the summary and the annotation lead with.
export function reviewReport(report, { exitCode, root }) {
  const review = { errors: [], warnings: [], rows: [], serverVersion: null };
  const fail = (file, title, message) => review.errors.push({ file, title, message });
  const warn = (file, title, message) => review.warnings.push({ file, title, message });

  if (exitCode !== EXIT_PLANNED && exitCode !== EXIT_REFUSED) {
    fail(null, "Plan incomplete", `pg-sprite exited ${exitCode}. Its log is in the "Plan" step.`);
  }
  if (report === null || typeof report !== "object") {
    fail(null, "No plan", "pg-sprite printed no plan. Its log is in the \"Plan\" step.");
    return review;
  }
  if (report.format_version !== FORMAT_VERSION) {
    fail(null, "Plan format changed", `pg-sprite printed plan format ${report.format_version}, and this check reads format ${FORMAT_VERSION}. Update scripts/schema-plan.mjs with the pg-sprite pin.`);
    return review;
  }

  for (const entry of report.files ?? []) {
    const file = path.relative(root, path.resolve(root, entry.path));
    // Every finding below is about this file.
    const findings = {
      fail: (title, message) => fail(file, title, message),
      warn: (title, message) => warn(file, title, message),
    };
    if (!KNOWN_OUTCOMES.has(entry.outcome)) {
      findings.fail("Unknown to this check", `pg-sprite reported outcome "${entry.outcome}", which this check does not know.`);
      continue;
    }
    if (entry.outcome === "error") {
      findings.fail("pg-sprite could not plan this file", sentence(entry.error ?? "no reason given"));
      continue;
    }
    const result = entry.result ?? {};
    review.serverVersion ??= result.server_version ?? null;
    const target = qualifiedName(result);

    if (!Array.isArray(result.statements)) {
      // A file-level verdict: pg-sprite stopped at the first change it
      // refused, and planned none of the file's other changes.
      if (entry.outcome === "refused") {
        refusal(result, "this file", findings);
        findings.warn("Rest of the file not planned", "pg-sprite stops at the first change it refuses, so if this file changes anything else, none of it was planned. Check those changes against docs/database.md by hand, or move the refused change to a PR of its own so pg-sprite plans the rest.");
      }
      continue;
    }

    let refusedStatements = 0;
    for (const statement of result.statements) {
      if (statement.disposition !== "execute") {
        refusedStatements++;
      }
      const row = reviewStatement(statement, target, findings);
      if (row) {
        review.rows.push({ file, ...row });
      }
    }
    if (entry.outcome === "refused" && refusedStatements === 0) {
      findings.fail("Plan incomplete", "pg-sprite refused this file, and this check found no refused statement in it. Its log is in the \"Plan\" step.");
    }
    for (const advisory of result.advisories ?? []) {
      reviewAdvisory(advisory, target, findings);
    }
  }

  const refusedFiles = (report.files ?? []).filter((entry) => entry.outcome === "refused");
  if (exitCode === EXIT_REFUSED && refusedFiles.length === 0) {
    fail(null, "Plan incomplete", "pg-sprite exited 2, which means it refused a file, and the plan names no refused file. Its log is in the \"Plan\" step.");
  }

  const directory = report.directory ? path.relative(root, path.resolve(root, report.directory)) : "schema";
  for (const object of report.source_only ?? []) {
    warn(null, `Removed from ${directory}/`, `\`${object}\` is gone from ${directory}/, and the plan drops nothing for it. Drop it in a contract step of its own (Rule 5).`);
  }
  return review;
}

// reviewStatement records what one planned statement breaks or needs, and
// returns its row in the plan table, or null for a statement whose route or
// disposition this check does not know.
function reviewStatement(statement, target, findings) {
  const what = `\`${statement.kind}\` on \`${target}\``;
  const unknown = unknownShape(statement, what);
  if (unknown) {
    findings.fail("Unknown to this check", unknown);
    return null;
  }
  if (statement.disposition === "execute") {
    reviewRunnable(statement, what, target, findings);
  } else {
    reviewHeld(statement, what, target, findings);
  }
  return verdict(statement);
}

// unknownShape names a route or disposition this check does not know, or
// returns null when it knows both.
function unknownShape(statement, what) {
  if (!KNOWN_ROUTES.has(statement.route)) {
    return `pg-sprite chose route "${statement.route}" for ${what}, which this check does not know.`;
  }
  if (!KNOWN_DISPOSITIONS.has(statement.disposition)) {
    return `pg-sprite gave ${what} disposition "${statement.disposition}", which this check does not know.`;
  }
  return null;
}

// reviewHeld records a statement pg-sprite will not run: refused, a rename,
// blocking as written, or a rewrite it cannot run yet.
function reviewHeld(statement, what, target, findings) {
  if (isRefused(statement)) {
    refusal(statement, what, findings);
  } else if (renames(statement)) {
    findings.fail("Rule 5: breaks the running release", `${capitalize(what)} renames something the running release still reads, so its queries fail as soon as the rename commits. ${manualSteps(statement.guidance)}`);
  } else if (statement.disposition === "rewrite-required") {
    findings.fail("Rule 6: blocks writes as written", `${capitalize(what)} blocks writes while it runs, and pg-sprite has no online form it can run instead. ${manualSteps(statement.guidance)}`);
  } else {
    findings.fail("Rule 6: rewrites the table", `${operations(statement)} rewrites every row of \`${target}\`, and pg-sprite cannot run it online yet. Use the expand and contract steps in docs/database.md instead.`);
  }
}

// reviewRunnable records what a statement pg-sprite would run breaks or
// needs before it ships.
function reviewRunnable(statement, what, target, findings) {
  if (statement.route === "copy-and-swap") {
    findings.fail("Rule 6: rewrites the table", `${operations(statement)} rewrites every row of \`${target}\`. Use the expand and contract steps in docs/database.md instead.`);
  }
  if (addsNotNullWithoutDefault(statement)) {
    findings.fail("Rule 5: breaks the running release", `${operations(statement)} adds a NOT NULL column with no default to \`${target}\`. The running release's \`INSERT\`s omit it and fail, even on an empty table. PostgreSQL also refuses the add once the table holds a row, which pg-sprite could not see because it planned against an empty table. Add the column nullable, deploy writers, backfill, then add the constraint (docs/database.md).`);
  }
  if (statement.destructive) {
    findings.warn("Drop needs a contract step", `${operations(statement)} deletes data from \`${target}\`. Ship it only after no running release reads it (Rule 5).`);
  }
  if (PARTITIONED_EXECUTIONS.has(statement.execution)) {
    findings.warn("Partitioned table needs its own procedure", `pg-sprite runs ${what} as \`${statement.execution}\`, which docs/database.md keeps outside out-of-band apply. The PR must name the reviewed procedure that runs it (Rule 6).`);
  }
}

// renames says whether a statement renames a column or table: pg-sprite
// marks it rewrite-required because no SQL replaces it, but what it breaks
// is the running release's queries, not the table's writes.
function renames(statement) {
  return (statement.decisions ?? []).some((d) => d.reason === "app-breaking-rename");
}

// addsNotNullWithoutDefault spots an ADD COLUMN that PostgreSQL refuses on a
// table with rows. pg-sprite refuses it only when the live table has rows,
// and the scratch tables it plans against have none. A generated, identity
// or serial column fills every row, so it is left out; `DEFAULT NULL` and
// `DEFAULT (NULL)` fill nothing, so they are not. Quoted names and strings
// are blanked first, so `COLLATE "default"` is not read as a default. Known
// gaps: a default expression that only evaluates to NULL, such as
// `CAST(NULL AS int)`, and a column whose type is a NOT NULL domain, which
// never spells NOT NULL, both pass. This reads
// the SQL until a pg-sprite release carries `diff --assume-tables-hold-rows`
// (block/pg-sprite#862), which refuses all of these from the catalog.
function addsNotNullWithoutDefault(statement) {
  if (statement.kind !== "add-column") {
    return false;
  }
  const sql = (statement.sql ?? "").replace(/"(?:[^"]|"")*"/g, '""').replace(/'(?:[^']|'')*'/g, "''");
  const notNull = /\bNOT\s+NULL\b|\bPRIMARY\s+KEY\b/i.test(sql);
  const fills = /\bDEFAULT\s+(?![(\s]*NULL\b)|\bGENERATED\b|\b(?:small|big)?serial\b/i.test(sql);
  return notNull && !fills;
}

// Each advisory pg-sprite can attach to a file's plan, as the warning it
// raises, or null for one that needs nothing from a reviewer.
const ADVISORIES = {
  "enum-label-kept": (target, a) => ["Enum label stays", `\`${target}\` keeps label \`${a.label}\`, because PostgreSQL cannot drop a label from an enum type.`],
  "partition-undeclared": (target, a) => ["Partition not declared", `\`${target}\` has partition \`${a.partition}\`, which the file does not declare. The plan never drops or detaches a partition, so it stays.`],
  "partition-bound-differs": (target, a) => ["Partition bound differs", `Partition \`${a.partition}\` of \`${target}\` has bound \`${a.bound}\`, and the file declares \`${a.desired_bound}\`. The plan never re-bounds a partition, so the live bound stays.`],
  "invalid-index-rebuild": (target, a) => ["Invalid index in the way", `\`${target}\` has invalid index \`${a.index}\` under a name the file declares, so the planned \`CREATE INDEX\` cannot run until it is removed.`],
  "invalid-index-undeclared": (target, a) => ["Invalid index left in place", `\`${target}\` has invalid index \`${a.index}\`, which the file does not declare. The plan does not drop it.`],
  // A column added, dropped or retyped changes the row type, which the
  // statement's own row and the Rule 5 drop warning already cover.
  "row-type-change": null,
};

// reviewAdvisory warns for an advisory a reviewer needs to see, and fails
// for one this check does not know.
function reviewAdvisory(advisory, target, findings) {
  if (!Object.hasOwn(ADVISORIES, advisory.kind)) {
    findings.fail("Unknown to this check", `pg-sprite attached advisory "${advisory.kind}" to \`${target}\`, which this check does not know.`);
    return;
  }
  const describe = ADVISORIES[advisory.kind];
  if (describe) {
    findings.warn(...describe(target, advisory));
  }
}

// isRefused says whether pg-sprite refused a planned statement. A statement
// refused by its route says so in both fields. One refused by a plan-level
// rule keeps the route it would have run on and sets only the disposition.
function isRefused(statement) {
  return statement.route === "refuse" || statement.disposition === "refuse";
}

// manualSteps points a rewrite-required statement at the steps pg-sprite
// names for it.
function manualSteps(guidance) {
  if (!guidance) {
    return "Split it into online steps by hand.";
  }
  return `Split it into the online steps pg-sprite calls \`${guidance}\`: ${GUIDANCE_DOCS}#${guidance}`;
}

// refusal records a refused statement or file by its refusal class.
function refusal(verdict, what, findings) {
  const severity = REFUSAL_CLASSES[verdict.class];
  const detail = verdict.detail ? ` ${sentence(verdict.detail)}` : "";
  if (severity === undefined) {
    findings.fail("Unknown to this check", `pg-sprite refused ${what} with class "${verdict.class}" (${verdict.reason}), which this check does not know.${detail}`);
    return;
  }
  if (severity === "warning" && refusesRewrite(verdict)) {
    findings.fail("Rule 6: rewrites the table", `${capitalize(what)} rewrites or blocks the table while it runs, which Rule 6 forbids whether or not pg-sprite can run it (\`${verdict.reason}\`). Use the expand and contract steps in docs/database.md instead.${detail}`);
    return;
  }
  switch (verdict.class) {
    case "capability-boundary":
      findings.warn("pg-sprite cannot run this online yet", `${capitalize(what)} needs a separately reviewed procedure, and the PR must name it (Rule 6, \`${verdict.reason}\`).${detail}`);
      return;
    case "no-online-safety-problem":
      findings.warn("Runs outside pg-sprite", `pg-sprite does not plan ${what}. ${OWNERS[verdict.owner] ?? `Its owner is "${verdict.owner}"`} (\`${verdict.reason}\`).${detail}`);
      return;
    case "by-design":
      findings.fail("pg-sprite never runs this form", `Write ${what} in a form pg-sprite can run online (\`${verdict.reason}\`).${detail}`);
      return;
    default:
      findings.fail("pg-sprite stopped", `pg-sprite stopped on ${what} (${verdict.class}: \`${verdict.reason}\`). Rerun the check, and report it to pg-sprite if it fails again.${detail}`);
  }
}

// refusesRewrite says whether a refused statement or file would rewrite or
// block the table: one on the copy route, or one whose kind or reason is a
// rewrite. A file-level verdict carries no kind or route, only its reason.
function refusesRewrite(verdict) {
  return verdict.route === "copy-and-swap" || REWRITE_REFUSAL_KINDS.has(verdict.kind) || REWRITE_REFUSAL_REASONS.has(verdict.reason);
}

// What a decision's reason means for the table, in words. A reason missing
// here is shown as pg-sprite's own name for it.
const REASONS = {
  "metadata-only": "Metadata only: no rows are read or rewritten.",
  "online-idiom": "Already written in its online form.",
  "fast-default": "PostgreSQL stores the default once: no row is rewritten.",
  "binary-coercible": "PostgreSQL relabels the type: no row is rewritten.",
  "safer-idiom": "As written it blocks writes while it runs.",
  "type-rewrite": "The type change rewrites every row.",
  "volatile-default": "PostgreSQL computes the default for every row.",
  "generated-stored": "A stored generated column is computed for every row.",
  "not-null-without-default": "Existing rows have no value for the column.",
  "app-breaking-rename": "Queries that use the old name fail as soon as it commits.",
};

// Statement kinds whose effect is clearer than their decision's reason.
const KIND_REASONS = {
  "create-table": "A new table locks nothing that exists.",
  "add-enum-value": "A new enum label locks no table.",
};

// verdict is one row of the plan table: the statement, what pg-sprite does
// with it, why, and the SQL it runs when that differs from the statement.
function verdict(statement) {
  if (isRefused(statement)) {
    return { sql: statement.sql, verdict: "Refused", why: `\`${statement.reason}\``, exec: [] };
  }
  const why = KIND_REASONS[statement.kind] ?? reasons(statement);
  const notRun = notRunVerdict(statement);
  if (notRun) {
    return { sql: statement.sql, verdict: notRun, why, exec: [] };
  }
  const exec = statement.exec_sql ?? [];
  const asWritten = exec.length === 1 && exec[0] === statement.sql;
  return { sql: statement.sql, verdict: runVerdict(statement, asWritten), why, exec: asWritten ? [] : exec };
}

// notRunVerdict names why the plan does not run a statement pg-sprite did
// not refuse, or returns null when it does.
function notRunVerdict(statement) {
  if (renames(statement)) {
    return "Breaks the running release";
  }
  if (statement.disposition === "rewrite-required") {
    return "Blocks as written";
  }
  if (statement.route === "copy-and-swap" || statement.disposition === "unavailable") {
    return "Rewrites the table";
  }
  return null;
}

// runVerdict says how a statement the plan runs touches the table.
function runVerdict(statement, asWritten) {
  if (statement.destructive) {
    return "Drops data";
  }
  if (PARTITIONED_EXECUTIONS.has(statement.execution)) {
    return "Needs its own procedure";
  }
  return asWritten ? "Online as written" : "Online in a safer form";
}

function reasons(statement) {
  const names = [...new Set((statement.decisions ?? []).map((d) => d.reason).filter(Boolean))];
  return names.map((name) => REASONS[name] ?? `\`${name}\``).join(" ");
}

function operations(statement) {
  const ops = (statement.decisions ?? []).map((d) => `\`${d.operation}\``);
  return ops.length > 0 ? ops.join(", ") : `\`${statement.kind}\``;
}

function qualifiedName(result) {
  const name = result.table ?? result.type ?? result.sequence ?? result.name;
  if (!name) {
    return "this file's object";
  }
  return result.schema ? `${result.schema}.${name}` : name;
}

function capitalize(text) {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function sentence(text) {
  const capitalized = capitalize(text.trim());
  return /[.!?]$/.test(capitalized) ? capitalized : `${capitalized}.`;
}

// mergeReviews combines the reviews of several schema directories into one,
// so the summary has one result line for the whole change.
export function mergeReviews(reviews) {
  return {
    errors: reviews.flatMap((r) => r.errors),
    warnings: reviews.flatMap((r) => r.warnings),
    rows: reviews.flatMap((r) => r.rows),
    serverVersion: reviews.find((r) => r.serverVersion)?.serverVersion ?? null,
  };
}

// renderSummary is the job summary's markdown. It leads with the result and
// what needs a reviewer's attention, then lists every planned statement.
// `context` names the pg-sprite version and the base branch for the header.
export function renderSummary(review, context = {}) {
  const lines = ["## pg-sprite plan", ""];
  const header = [
    context.pgSpriteVersion ? `pg-sprite ${context.pgSpriteVersion}` : "pg-sprite",
    review.serverVersion ? `PostgreSQL ${review.serverVersion}` : null,
    context.baseRef ? `planned from \`${context.baseRef}\`` : "planned from the base branch",
    "plan only, nothing ran",
  ].filter(Boolean);
  lines.push(header.join(" · "), "");

  const { errors, warnings, rows } = review;
  lines.push(...banner(review), "");
  if (errors.length === 0 && warnings.length === 0 && rows.length === 0) {
    return lines.join("\n");
  }

  const findings = (heading, items) => {
    if (items.length === 0) {
      return;
    }
    lines.push(`### ${heading}`, "");
    for (const { file, title, message } of items) {
      lines.push(`**${title}**${file ? ` · \`${file}\`` : ""}  `, message, "");
    }
  };
  findings("Fails the check", errors);
  findings("Needs a reviewed step", warnings);

  if (rows.length > 0) {
    lines.push("### Plan", "", "| File | Statement | Verdict |", "|---|---|---|");
    for (const row of rows) {
      const runs = row.exec.length > 0 ? `<br>pg-sprite runs instead:<br>${steps(row.exec)}` : "";
      lines.push(`| ${cellCode(row.file.replace(/^schema\//, ""))} | ${cellCode(row.sql)} | **${row.verdict}**<br>${cellText(row.why)}${runs} |`);
    }
    lines.push("");
  }
  return lines.join("\n");
}

// steps lists the SQL pg-sprite runs in a table cell, numbered when there is
// more than one statement.
function steps(exec) {
  if (exec.length === 1) {
    return cellCode(exec[0]);
  }
  return exec.map((sql, i) => `${i + 1}. ${cellCode(sql)}`).join("<br>");
}

// banner is the one-line result. It is a plain line, not a GitHub alert,
// because an alert does not render inside a collapsed block or every page
// that shows the summary.
function banner({ errors, warnings, rows }) {
  const count = (n, one, many) => `${n} ${n === 1 ? one : many}`;
  if (errors.length > 0) {
    return [`❌ **Fails.** Fix ${errors.length === 1 ? "the finding" : `the ${errors.length} findings`} below before this PR merges.`];
  }
  if (warnings.length > 0) {
    return [`⚠️ **Passes with ${count(warnings.length, "warning", "warnings")}.** ${warnings.length === 1 ? "It needs" : "Each needs"} a reviewed step before it ships.`];
  }
  if (rows.length === 0) {
    return ["✅ **No database change.** pg-sprite plans nothing for this PR."];
  }
  return [`✅ **Every statement runs online.** ${count(rows.length, "statement", "statements")} planned.`];
}

// cellCode is inline code that survives a table cell: a pipe would end the
// cell, and a backtick in the SQL would end the code span.
function cellCode(text) {
  const fence = text.includes("`") ? "`` " : "`";
  const close = fence === "`" ? "`" : " ``";
  return `${fence}${text.replaceAll("|", "\\|").replaceAll("\n", " ")}${close}`;
}

function cellText(text) {
  return text.replaceAll("|", "\\|").replaceAll("\n", " ");
}

// annotations are GitHub workflow commands that mark each finding on its file.
export function annotations(review) {
  const command = (level, { file, title, message }) => {
    const props = [file ? `file=${escapeProperty(file)}` : null, title ? `title=${escapeProperty(title)}` : null].filter(Boolean);
    return `::${level}${props.length > 0 ? ` ${props.join(",")}` : ""}::${escapeData(message)}`;
  };
  return [
    ...review.errors.map((f) => command("error", f)),
    ...review.warnings.map((f) => command("warning", f)),
  ];
}

function escapeData(value) {
  return value.replaceAll("%", "%25").replaceAll("\r", "%0D").replaceAll("\n", "%0A");
}

function escapeProperty(value) {
  return escapeData(value).replaceAll(":", "%3A").replaceAll(",", "%2C");
}

// main reviews one report per schema directory, each given as the report's
// path followed by the exit code pg-sprite printed it with.
function main(argv) {
  const pairs = [];
  for (let i = 0; i + 1 < argv.length; i += 2) {
    pairs.push([argv[i], argv[i + 1]]);
  }
  if (argv.length === 0 || argv.length % 2 !== 0 || pairs.some(([, exit]) => !/^\d+$/.test(exit))) {
    console.error("usage: node scripts/schema-plan.mjs <report.json> <pg-sprite exit code>...");
    return 2;
  }
  const review = mergeReviews(pairs.map(([reportPath, exit]) => reviewReport(readReport(reportPath), { exitCode: Number(exit), root: process.cwd() })));
  const summary = renderSummary(review, {
    pgSpriteVersion: process.env.PG_SPRITE_VERSION,
    baseRef: process.env.GITHUB_BASE_REF,
  });
  if (process.env.GITHUB_STEP_SUMMARY) {
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${summary}\n`);
  } else {
    console.log(summary);
  }
  for (const line of annotations(review)) {
    console.log(line);
  }
  return review.errors.length > 0 ? 1 : 0;
}

// readReport parses a report, or returns null for one that is missing or
// malformed, which the review fails as "No plan".
function readReport(reportPath) {
  try {
    return JSON.parse(readFileSync(reportPath, "utf8"));
  } catch (err) {
    console.error(`read ${reportPath}: ${err.message}`);
    return null;
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  process.exitCode = main(process.argv.slice(2));
}
