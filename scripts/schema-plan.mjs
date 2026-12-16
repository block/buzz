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
    if (!KNOWN_OUTCOMES.has(entry.outcome)) {
      fail(file, "Unknown to this check", `pg-sprite reported outcome "${entry.outcome}", which this check does not know.`);
      continue;
    }
    if (entry.outcome === "error") {
      fail(file, "pg-sprite could not plan this file", sentence(entry.error ?? "no reason given"));
      continue;
    }
    const result = entry.result ?? {};
    review.serverVersion ??= result.server_version ?? null;
    const target = qualifiedName(result);

    if (!Array.isArray(result.statements)) {
      // A file-level verdict: pg-sprite planned nothing for the file.
      if (entry.outcome === "refused") {
        refusal(file, result, "this file", fail, warn);
      }
      continue;
    }

    let refusedStatements = 0;
    for (const statement of result.statements) {
      if (!KNOWN_ROUTES.has(statement.route)) {
        fail(file, "Unknown to this check", `pg-sprite chose route "${statement.route}" for \`${statement.kind}\` on \`${target}\`, which this check does not know.`);
        continue;
      }
      review.rows.push({ file, ...verdict(statement) });
      if (isRefused(statement)) {
        refusedStatements++;
        refusal(file, statement, `\`${statement.kind}\` on \`${target}\``, fail, warn);
        continue;
      }
      if (statement.route === "copy-and-swap") {
        fail(file, "Rule 6: rewrites the table", `${operations(statement)} rewrites every row of \`${target}\`. Use the expand and contract steps in docs/database.md instead.`);
      }
      if (statement.destructive) {
        warn(file, "Drop needs a contract step", `${operations(statement)} deletes data from \`${target}\`. Ship it only after no running release reads it (Rule 5).`);
      }
    }
    if (entry.outcome === "refused" && refusedStatements === 0) {
      fail(file, "Plan incomplete", "pg-sprite refused this file, and this check found no refused statement in it. Its log is in the \"Plan\" step.");
    }
    for (const advisory of result.advisories ?? []) {
      if (advisory.kind === "enum-label-kept") {
        warn(file, "Enum label stays", `\`${target}\` keeps label \`${advisory.label}\`, because PostgreSQL cannot drop a label from an enum type.`);
      }
    }
  }

  const refusedFiles = (report.files ?? []).filter((entry) => entry.outcome === "refused");
  if (exitCode === EXIT_REFUSED && refusedFiles.length === 0) {
    fail(null, "Plan incomplete", "pg-sprite exited 2, which means it refused a file, and the plan names no refused file. Its log is in the \"Plan\" step.");
  }

  for (const object of report.source_only ?? []) {
    warn(null, "Removed from schema/", `\`${object}\` is gone from schema/, and the plan drops nothing for it. Drop it in a contract step of its own (Rule 5).`);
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
    fail(file, "Unknown to this check", `pg-sprite refused ${what} with class "${verdict.class}" (${verdict.reason}), which this check does not know.${detail}`);
    return;
  }
  switch (verdict.class) {
    case "capability-boundary":
      warn(file, "pg-sprite cannot run this online yet", `${capitalize(what)} needs a separately reviewed procedure, and the PR must name it (Rule 6, \`${verdict.reason}\`).${detail}`);
      return;
    case "no-online-safety-problem":
      warn(file, "Runs outside pg-sprite", `pg-sprite does not plan ${what}. ${OWNERS[verdict.owner] ?? `Its owner is "${verdict.owner}"`} (\`${verdict.reason}\`).${detail}`);
      return;
    case "by-design":
      fail(file, "pg-sprite never runs this form", `Write ${what} in a form pg-sprite can run online (\`${verdict.reason}\`).${detail}`);
      return;
    case "project-rule":
      if (verdict.reason === "foreign-key-refused") {
        fail(file, "Rule 2: no foreign keys", `${capitalize(what)} adds a foreign key. Remove it and check the reference in the application transaction instead.`);
        return;
      }
      fail(file, "Buzz schema rule", `A Buzz schema rule refused ${what} (\`${verdict.reason}\`).${detail}`);
      return;
    default:
      fail(file, "pg-sprite stopped", `pg-sprite stopped on ${what} (${verdict.class}: \`${verdict.reason}\`). Rerun the check, and report it to pg-sprite if it fails again.${detail}`);
  }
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
};

// Statement kinds whose effect is clearer than their decision's reason.
const KIND_REASONS = {
  "create-table": "A new table locks nothing that exists.",
  "add-enum-value": "A new enum label locks no table.",
};

// verdict is one row of the plan table: the statement, what pg-sprite does
// with it, why, and the SQL it runs when that differs from the statement.
function verdict(statement) {
  const exec = statement.exec_sql ?? [];
  const asWritten = exec.length === 1 && exec[0] === statement.sql;
  const why = KIND_REASONS[statement.kind] ?? reasons(statement);
  if (isRefused(statement)) {
    return { sql: statement.sql, verdict: "Refused", why: `\`${statement.reason}\``, exec: [] };
  }
  if (statement.route === "copy-and-swap") {
    return { sql: statement.sql, verdict: "Rewrites the table", why, exec: [] };
  }
  if (statement.destructive) {
    return { sql: statement.sql, verdict: "Drops data", why, exec: asWritten ? [] : exec };
  }
  if (!asWritten) {
    return { sql: statement.sql, verdict: "Online in a safer form", why, exec };
  }
  return { sql: statement.sql, verdict: "Online as written", why, exec: [] };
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

// renderSummary is the job summary's markdown. It leads with the result and
// what needs a reviewer's attention, then lists every planned statement.
// `context` names the pg-sprite version and the base branch for the header.
export function renderSummary(review, context = {}) {
  const lines = ["## pg-sprite plan", ""];
  const header = [
    context.pgSpriteVersion ? `pg-sprite ${context.pgSpriteVersion}` : "pg-sprite",
    review.serverVersion ? `PostgreSQL ${review.serverVersion}` : null,
    context.baseRef ? `planned from \`schema/\` on \`${context.baseRef}\`` : "planned from the base branch's `schema/`",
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
  return [`✅ **Every statement runs online.** ${count(rows.length, "statement", "statements")}, all allowed by docs/database.md.`];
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

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  process.exitCode = main(process.argv.slice(2));
}
