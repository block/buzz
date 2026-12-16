#!/usr/bin/env node
// =============================================================================
// schema-plan.mjs — review the plan pg-sprite makes for a change to schema/
// =============================================================================
// The schema plan workflow runs
//
//   pg-sprite diff --source-dir <base>/schema --target-dir schema --json
//
// which loads the base branch's schema into a scratch PostgreSQL and plans,
// file by file, what it would run to reach this branch's schema. This script
// reads that report, writes the plan to the job summary, and annotates each
// file that needs attention:
//
//   error    the change breaks docs/database.md, or the run itself failed.
//            Rule 6: a change that rewrites a table (pg-sprite's background
//            copy route), and a refusal pg-sprite will never lift.
//   warning  the change is allowed but needs a reviewed step of its own:
//            a drop (a contract step under Rule 5), a table removed from
//            schema/ (the plan drops nothing for it), a change pg-sprite
//            cannot run online yet (Rule 6 wants a reviewed procedure), or
//            a statement it leaves to an operator.
//
// Rules 1, 2 and 4 (no triggers, functions or foreign keys, and the schema/
// layout) are `just migration-lint`'s job, so this script does not repeat
// them. Anything it does not recognize fails the check: a new pg-sprite
// route, outcome or refusal class needs a decision here first.
//
// Usage: node scripts/schema-plan.mjs <report.json> <pg-sprite exit code>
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
  // A rule this check turned on refused the change, such as no foreign keys.
  "project-rule": "error",
};

// Who pg-sprite says runs work it does not plan, as a sentence for the summary.
const OWNERS = {
  "data-change-runner": "It runs as a backfill (Rule 3)",
  "declarative-front-door": "The tool that applies schema/ runs it",
  "direct-operator": "An operator runs it by hand",
  provisioning: "Access and replication provisioning runs it",
};

const KNOWN_OUTCOMES = new Set(["changes", "no_changes", "refused", "error"]);
const KNOWN_ROUTES = new Set(["native", "copy-and-swap", "refuse"]);

// reviewReport classifies a parsed pg-sprite directory report. `root` is the
// checkout the report's paths are made relative to.
export function reviewReport(report, { exitCode, root }) {
  const review = { errors: [], warnings: [], files: [] };
  const fail = (file, message) => review.errors.push({ file, message });
  const warn = (file, message) => review.warnings.push({ file, message });

  if (exitCode !== EXIT_PLANNED && exitCode !== EXIT_REFUSED) {
    fail(null, `pg-sprite exited ${exitCode}, so the plan is incomplete. Its log is in the "Plan" step.`);
  }
  if (report === null || typeof report !== "object") {
    fail(null, "pg-sprite printed no plan. Its log is in the \"Plan\" step.");
    return review;
  }
  if (report.format_version !== FORMAT_VERSION) {
    fail(null, `pg-sprite printed plan format ${report.format_version}, and this check reads format ${FORMAT_VERSION}. Update scripts/schema-plan.mjs with the pg-sprite pin.`);
    return review;
  }

  for (const entry of report.files ?? []) {
    const file = path.relative(root, path.resolve(root, entry.path));
    if (!KNOWN_OUTCOMES.has(entry.outcome)) {
      fail(file, `pg-sprite reported outcome "${entry.outcome}", which this check does not know.`);
      continue;
    }
    if (entry.outcome === "error") {
      fail(file, `pg-sprite could not plan this file: ${entry.error ?? "no reason given"}.`);
      continue;
    }
    const result = entry.result ?? {};
    const target = qualifiedName(result);

    if (!Array.isArray(result.statements)) {
      // A file-level verdict: pg-sprite planned nothing for the file.
      if (entry.outcome === "refused") {
        refusal(file, result, `this file`, fail, warn);
      }
      continue;
    }

    const statements = [];
    let refusedStatements = 0;
    for (const statement of result.statements) {
      statements.push(planned(statement));
      if (!KNOWN_ROUTES.has(statement.route)) {
        fail(file, `pg-sprite chose route "${statement.route}" for \`${statement.kind}\` on \`${target}\`, which this check does not know.`);
        continue;
      }
      if (isRefused(statement)) {
        refusedStatements++;
        refusal(file, statement, `\`${statement.kind}\` on \`${target}\``, fail, warn);
        continue;
      }
      if (statement.route === "copy-and-swap") {
        fail(file, `Rule 6: ${operations(statement)} rewrites \`${target}\`. Use the expand and contract steps in docs/database.md instead.`);
      }
      if (statement.destructive) {
        warn(file, `Rule 5: ${operations(statement)} drops data from \`${target}\`. Ship it only as a contract step, after no running release reads it.`);
      }
    }
    if (entry.outcome === "refused" && refusedStatements === 0) {
      fail(file, "pg-sprite refused this file, and this check found no refused statement in it. Its log is in the \"Plan\" step.");
    }
    for (const advisory of result.advisories ?? []) {
      if (advisory.kind === "enum-label-kept") {
        warn(file, `The plan keeps label \`${advisory.label}\` in \`${target}\`, because PostgreSQL cannot drop a label from an enum type.`);
      }
    }
    if (statements.length > 0) {
      review.files.push({ file, target, statements });
    }
  }

  const refusedFiles = (report.files ?? []).filter((entry) => entry.outcome === "refused");
  if (exitCode === EXIT_REFUSED && refusedFiles.length === 0) {
    fail(null, "pg-sprite exited 2, which means it refused a file, and the plan names no refused file. Its log is in the \"Plan\" step.");
  }

  for (const object of report.source_only ?? []) {
    warn(null, `\`${object}\` is in the base branch's schema/ and not in this one. The plan drops nothing for it. A drop is a contract step (Rule 5) and needs a reviewed step of its own.`);
  }
  return review;
}

// isRefused says whether pg-sprite refused a planned statement. A statement
// refused by its route says so in both fields. One refused by a plan-level
// rule, such as a foreign key under --refuse-foreign-keys, keeps the route it
// would have run on and sets only the disposition.
function isRefused(statement) {
  return statement.route === "refuse" || statement.disposition === "refuse";
}

// refusal records a refused statement or file by its refusal class.
function refusal(file, verdict, what, fail, warn) {
  const severity = REFUSAL_CLASSES[verdict.class];
  const detail = verdict.detail ? ` ${sentence(verdict.detail)}` : "";
  if (severity === undefined) {
    fail(file, `pg-sprite refused ${what} with class "${verdict.class}" (${verdict.reason}), which this check does not know.${detail}`);
    return;
  }
  switch (verdict.class) {
    case "capability-boundary":
      warn(file, `pg-sprite cannot run ${what} online yet (${verdict.reason}). Rule 6 needs a separately reviewed procedure for it, and the PR must name it.${detail}`);
      return;
    case "no-online-safety-problem":
      warn(file, `pg-sprite does not plan ${what}. ${OWNERS[verdict.owner] ?? `Its owner is "${verdict.owner}"`} (${verdict.reason}).${detail}`);
      return;
    case "by-design":
      fail(file, `pg-sprite never runs ${what} in this form (${verdict.reason}). Write the change in a form it can run online.${detail}`);
      return;
    case "project-rule":
      if (verdict.reason === "foreign-key-refused") {
        fail(file, `pg-sprite refused ${what} because it adds a foreign key. Buzz keeps foreign keys out of the database (Rule 2). Remove the foreign key and check the reference in the application transaction.`);
        return;
      }
      fail(file, `A Buzz schema rule refused ${what} (${verdict.reason}).${detail}`);
      return;
    default:
      fail(file, `pg-sprite stopped on ${what} (${verdict.class}: ${verdict.reason}). Rerun the check, and report it to pg-sprite if it fails again.${detail}`);
  }
}

// planned is what the summary shows for one statement: the SQL the file asks
// for and, when pg-sprite runs something else, what it runs instead.
function planned(statement) {
  const exec = statement.exec_sql ?? [];
  const asWritten = exec.length === 1 && exec[0] === statement.sql;
  let runs = "as written";
  if (statement.route === "refuse") {
    runs = "refused";
  } else if (statement.route === "copy-and-swap") {
    runs = "background copy";
  } else if (!asWritten) {
    runs = "rewritten";
  }
  return { sql: statement.sql, runs, exec: asWritten ? [] : exec };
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

function sentence(text) {
  const trimmed = text.trim();
  const capitalized = trimmed.charAt(0).toUpperCase() + trimmed.slice(1);
  return /[.!?]$/.test(capitalized) ? capitalized : `${capitalized}.`;
}

// renderSummary is the job summary's markdown.
export function renderSummary(review) {
  const lines = ["## Schema plan", ""];
  if (review.errors.length === 0 && review.warnings.length === 0 && review.files.length === 0) {
    lines.push("pg-sprite plans no change to the database for this PR.", "");
    return lines.join("\n");
  }
  const section = (title, items) => {
    if (items.length === 0) {
      return;
    }
    lines.push(`### ${title}`, "");
    for (const { file, message } of items) {
      lines.push(file ? `- \`${file}\`: ${message}` : `- ${message}`);
    }
    lines.push("");
  };
  section("Fails the check", review.errors);
  section("Warnings", review.warnings);
  if (review.files.length > 0) {
    lines.push("### What pg-sprite would run", "");
    for (const { file, target, statements } of review.files) {
      lines.push(`#### \`${target}\` (\`${file}\`)`, "");
      for (const { sql, runs, exec } of statements) {
        lines.push(`${label(runs)}:`, "", "```sql", `${sql};`, "```", "");
        if (exec.length > 0) {
          lines.push("pg-sprite runs it as:", "", "```sql", ...exec.map((s) => `${s};`), "```", "");
        }
      }
    }
  }
  return lines.join("\n");
}

function label(runs) {
  switch (runs) {
    case "as written":
      return "Runs as written";
    case "rewritten":
      return "Runs in a safer form";
    case "background copy":
      return "Rewrites the table with a background copy";
    default:
      return "Refused";
  }
}

// annotations are GitHub workflow commands that mark each finding on its file.
export function annotations(review) {
  const command = (level, { file, message }) => {
    const props = file ? ` file=${escapeProperty(file)}` : "";
    return `::${level}${props}::${escapeData(message)}`;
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

function main(argv) {
  if (argv.length !== 2 || !/^\d+$/.test(argv[1])) {
    console.error("usage: node scripts/schema-plan.mjs <report.json> <pg-sprite exit code>");
    return 2;
  }
  const [reportPath, exit] = argv;
  let report = null;
  try {
    report = JSON.parse(readFileSync(reportPath, "utf8"));
  } catch (err) {
    console.error(`read ${reportPath}: ${err.message}`);
  }
  const review = reviewReport(report, { exitCode: Number(exit), root: process.cwd() });
  const summary = renderSummary(review);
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

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  process.exitCode = main(process.argv.slice(2));
}
