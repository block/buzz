import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  appendFileSync,
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  chooseRust,
  classify,
  cratePackage,
  hunkRanges,
  ITERATIONS,
  infraTest,
  parseJunit,
  runners,
  rustFeatureGraphs,
  rustGroups,
  rustImporters,
  rustIncludedTests,
  rustIncludes,
  rustModulePath,
  rustModules,
  rustTarget,
  rustTargetRoot,
  rustTests,
  selectRust,
  selectTests,
} from "./flake-check.mjs";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const root = fileURLToPath(new URL("../", import.meta.url));
const git = (args, env = {}) =>
  execFileSync("git", ["-c", "core.hooksPath=/dev/null", ...args], {
    cwd: root,
    encoding: "utf8",
    env: { ...process.env, ...env },
  });
// `select` over a synthetic head tree: HEAD's tree with a comment appended to
// each given file, so only those files differ and no test body changes. The
// outputs are keyed per runner as the workflow reads them. The selector
// writes its summary and outputs to $GITHUB_STEP_SUMMARY and $GITHUB_OUTPUT
// when they are set (as under Actions, where this suite also runs) and to
// stdout otherwise, so the child gets one contract or the other by `github`,
// never whichever the parent happens to have.
function selectAppending(files, { github = false } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "flake-select-"));
  try {
    const env = { GIT_INDEX_FILE: join(dir, "index") };
    git(["read-tree", "HEAD"], env);
    for (const file of files) {
      const blob = execFileSync("git", ["hash-object", "-w", "--stdin"], {
        cwd: root,
        encoding: "utf8",
        input: `${git(["show", `HEAD:${file}`])}// flake-check probe\n`,
      }).trim();
      git(["update-index", "--cacheinfo", `100644,${blob},${file}`], env);
    }
    const tree = git(["write-tree"], env).trim();
    const { GITHUB_STEP_SUMMARY, GITHUB_OUTPUT, ...inherited } = process.env;
    const routed = {
      GITHUB_STEP_SUMMARY: join(dir, "summary.md"),
      GITHUB_OUTPUT: join(dir, "output.txt"),
    };
    const result = spawnSync(
      process.execPath,
      [join(root, "scripts/flake-check.mjs"), "select", "HEAD", tree],
      {
        cwd: root,
        encoding: "utf8",
        env: github ? { ...inherited, ...routed } : inherited,
      },
    );
    assert.equal(result.status, 0, result.stderr);
    const summary = github
      ? readFileSync(routed.GITHUB_STEP_SUMMARY, "utf8")
      : result.stdout;
    const output = github
      ? readFileSync(routed.GITHUB_OUTPUT, "utf8")
      : result.stdout;
    const outputs = Object.fromEntries(
      [...output.matchAll(/^(\w+)=(.*)$/gm)].map(([, key, value]) => [
        key,
        value.split(" ").filter(Boolean),
      ]),
    );
    return { summary, outputs, stdout: result.stdout };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
// A hunk writing new-side lines start..end; by default it removed nothing.
const hunk = (start, end, removed = { start: start + 1, end: start }) => ({
  start,
  end,
  removed,
});
// A -U0 diff of (old start, old count, new start, new count) hunks.
const diff = (...hunks) =>
  hunks.map(([o, oc, n, nc]) => `@@ -${o},${oc} +${n},${nc} @@`).join("\n");

test("classification follows each runner's test file layout", () => {
  for (const [file, runner] of [
    ["crates/buzz-core/src/filter.rs", "rust"],
    ["crates/buzz-test-client/tests/e2e_relay.rs", "rust"],
  ])
    assert.equal(classify(file), runner, file);
  for (const file of [
    "crates/buzz-core/Cargo.toml",
    "crates/buzz-workflow/tests/fixtures/reqwest-selection/src/main.rs",
    "crates/buzz-core/build.rs",
    "scripts/flake-check.test.mjs",
    "web/src/x.test.mjs",
    // Selections are shell-split downstream; refuse unusual names.
    "crates/buzz-core/src/$(id).rs",
  ])
    assert.equal(classify(file), undefined, file);
  // One output and one lane per runner.
  assert.deepEqual(runners, ["rust"]);
});

test("-U0 hunks map to new-side ranges, with deletions attached to the preceding line and their old-side lines kept", () => {
  const text = [
    "diff --git a/x.rs b/x.rs",
    "--- a/x.rs",
    "+++ b/x.rs",
    "@@ -1 +1 @@",
    "-use std::fmt;",
    "+use std::{fmt, io};",
    "@@ -12,0 +13,3 @@ fn a() {",
    "+    let x = 1;",
    "+    let y = 2;",
    "+    assert_eq!(x, y - 1);",
    "@@ -30,2 +33,0 @@ fn b() {",
    "-    removed();",
    "-    also_removed();",
    "@@ -1,3 +0,0 @@",
    "-gone",
    "",
  ].join("\n");
  assert.deepEqual(hunkRanges(text), [
    { start: 1, end: 1, removed: { start: 1, end: 1 } },
    { start: 13, end: 15, removed: { start: 12, end: 11 } },
    { start: 33, end: 33, removed: { start: 30, end: 31 } },
    { start: 0, end: 0, removed: { start: 1, end: 3 } },
  ]);
  assert.deepEqual(hunkRanges(""), []);
});

const rustSource = [
  "//! Module docs mentioning #[test] in prose.",
  "use std::fmt;",
  "",
  "pub fn code_under_test(input: &str) -> String {",
  "    let brace = '{';",
  '    let raw = r"\\";',
  '    format!("{brace}{raw}{input}")',
  "}",
  "",
  "#[cfg(test)]",
  "mod tests {",
  "    use super::*;",
  "",
  "    fn helper() -> &'static str {",
  '        "}"',
  "    }",
  "",
  "    /// Docs for the first test.",
  "    #[test]",
  "    fn plain() {",
  '        assert_eq!(code_under_test("x"), "{\\\\x");',
  "    }",
  "",
  '    #[tokio::test(flavor = "multi_thread")]',
  '    #[ignore = "requires Postgres }"]',
  "    async fn needs_infra() {",
  "        /* a block comment with a } brace",
  "           and #[test] inside */",
  "        helper();",
  "    }",
  "",
  "    #[ignore]",
  "    #[test]",
  "    pub(crate) fn also_ignored() {}",
  "",
  "    mod postgres_tests {",
  "        #[sqlx::test]",
  "        async fn in_nested_module(pool: Pool) -> Result<(), E> {",
  "            Ok(())",
  "        }",
  "    }",
  "}",
  "",
].join("\n");

test("Rust test functions span their attribute block to the closing brace, through strings, chars and comments, named by their inline module path", () => {
  assert.deepEqual(rustTests(rustSource), [
    { name: "tests::plain", start: 19, end: 22, ignored: false },
    { name: "tests::needs_infra", start: 24, end: 30, ignored: true },
    { name: "tests::also_ignored", start: 32, end: 34, ignored: true },
    {
      name: "tests::postgres_tests::in_nested_module",
      start: 37,
      end: 40,
      ignored: false,
    },
  ]);
  assert.deepEqual(rustTests("fn main() {}\n"), []);
});

test("same-named Rust tests in different modules are distinct, and a hunk selects only its own", () => {
  const source = [
    "mod alpha {",
    "    #[test]",
    "    fn same() {}",
    "}",
    "pub(crate) mod beta {",
    "    mod tests {",
    "        #[test]",
    "        fn same() { let _ = 1; }",
    "    }",
    "}",
    "",
  ].join("\n");
  assert.deepEqual(
    rustTests(source).map((test) => test.name),
    ["alpha::same", "beta::tests::same"],
  );
  assert.deepEqual(
    selectRust(diff([8, 1, 8, 1]), source, { previous: source }),
    {
      lines: [7],
      names: ["beta::tests::same"],
    },
  );
  // The file's path predicts the rest of the name; cargo's layout rules.
  for (const [file, modules] of [
    ["crates/buzz-relay/src/lib.rs", []],
    ["crates/buzz-relay/src/main.rs", []],
    ["crates/buzz-relay/src/api/mod.rs", ["api"]],
    ["crates/buzz-relay/src/handlers/auth.rs", ["handlers", "auth"]],
    ["crates/buzz-test-client/src/bin/mention.rs", []],
    ["crates/buzz-test-client/tests/e2e_relay.rs", []],
    ["crates/x/tests/suite/main.rs", []],
    ["crates/x/tests/suite/helpers.rs", ["helpers"]],
  ])
    assert.deepEqual(rustModulePath(file), modules, file);
  // Listed candidates: the predicted name wins; without it every suffix
  // match is kept rather than nothing.
  const candidates = [
    { binary: "buzz-relay", name: "api::relay_members::tests::same" },
    { binary: "buzz-relay", name: "handlers::auth::tests::same" },
    { binary: "buzz-relay", name: "handlers::auth::tests::other" },
    {
      binary: "buzz-relay::bin/buzz-relay",
      name: "handlers::auth::tests::same",
    },
  ];
  assert.deepEqual(
    chooseRust(
      [{ path: "tests::same", exact: "handlers::auth::tests::same" }],
      candidates,
    ),
    { chosen: [candidates[1], candidates[3]], unlisted: [] },
  );
  // An entry no candidate stands for is kept apart, not dropped.
  const gated = { path: "tests::gated", exact: "handlers::auth::tests::gated" };
  assert.deepEqual(
    chooseRust(
      [
        { path: "tests::same", exact: "elsewhere::tests::same" },
        { path: "tests::other", exact: "handlers::auth::tests::other" },
        gated,
      ],
      candidates,
    ),
    {
      chosen: [candidates[0], candidates[1], candidates[3], candidates[2]],
      unlisted: [gated],
    },
  );
});

test("Rust files build only the targets they can be part of, merged per package one whole flag each", () => {
  for (const [file, flags] of [
    ["crates/buzz-relay/src/api/mod.rs", [["--lib"], ["--bins"]]],
    ["crates/buzz-admin/src/main.rs", [["--bins"]]],
    ["crates/buzz-test-client/tests/e2e_relay.rs", [["--test", "e2e_relay"]]],
    ["crates/buzz-test-client/tests/e2e_git/owner_boundaries.rs", []],
  ])
    assert.deepEqual(rustTarget(file), flags, file);
  // Two integration tests keep two `--test` flags: `--test codec connection`
  // would make nextest filter on a test named "connection" and repeat nothing.
  const args = (...entries) =>
    [...rustGroups(entries).values()].map((group) => group.args);
  assert.deepEqual(
    args(
      "crates/buzz-audio-client/tests/codec.rs::roundtrip",
      "crates/buzz-audio-client/tests/connection.rs::connects",
    ),
    [["-p", "buzz-audio-client", "--test", "codec", "--test", "connection"]],
  );
  assert.deepEqual(
    args(
      "crates/buzz-audio-client/src/wire.rs::tests::frame",
      "crates/buzz-audio-client/src/jitter.rs::tests::order",
      "crates/buzz-audio-client/tests/codec.rs::roundtrip",
    ),
    [["-p", "buzz-audio-client", "--lib", "--bins", "--test", "codec"]],
  );
  // A custom-path file builds every target of its package; packages stay apart.
  assert.deepEqual(
    args(
      "crates/buzz-test-client/tests/e2e_relay.rs::connects",
      "crates/buzz-test-client/tests/e2e_git/owner_boundaries.rs::denies",
      "crates/buzz-admin/src/main.rs::tests::parses",
    ),
    [
      ["-p", "buzz-test-client"],
      ["-p", "buzz-admin", "--bins"],
    ],
  );
  assert.throws(
    () => rustGroups(["crates/buzz-core/build.rs::tests::a"]),
    /rust entry must be/,
  );
  // Packages the regular lanes test under a feature list in those graphs, in
  // order; the rest in their default graph alone.
  const graphs = (entries) =>
    [...rustGroups(entries).values()][0].graphs.map(({ args }) =>
      args.join(" "),
    );
  assert.deepEqual(
    [
      "crates/buzz-workflow/src/http.rs::tests::a",
      "crates/buzz-push-gateway/src/lib.rs::tests::b",
      "crates/buzz-core/src/filter.rs::tests::c",
      "crates/buzz-audit/src/lib.rs::tests::c",
      "crates/buzz-test-client/tests/e2e_relay.rs::d",
    ].map((entry) => graphs([entry])),
    [
      ["-p buzz-workflow --lib --bins --features reqwest"],
      [
        "-p buzz-push-gateway --lib --bins",
        "-p buzz-push-gateway --lib --bins --features personal-dev-app-attest",
      ],
      [
        "-p buzz-core --lib --bins",
        "-p buzz-core --lib --bins --features http-client",
      ],
      ["-p buzz-audit --lib --bins"],
      ["-p buzz-test-client --test e2e_relay"],
    ],
  );
  // Postgres-backed tests are excluded by name and binary, as the postgres-ci
  // default-filter selects them.
  assert.ok(infraTest("buzz_db", "event_store::postgres_tests::insert"));
  assert.ok(infraTest("postgres_relay", "admits"));
  assert.ok(infraTest("buzz_media", "tests::external_infra_s3::upload"));
  assert.ok(!infraTest("buzz_db", "tests::postgres_free"));
});

test("a helper under tests/ selects the integration binaries that include it", () => {
  const helper = "crates/x/tests/common/mod.rs";
  const includes = (target, ...lines) =>
    rustIncludes(target, `${lines.join("\n")}\n`, helper);
  // `mod common;` in a crate root, in any form; not in a comment or string.
  assert.ok(
    includes("crates/x/tests/a.rs", "mod common;", "#[test] fn t() {}"),
  );
  assert.ok(includes("crates/x/tests/a.rs", "pub(crate) mod   common ;"));
  assert.ok(!includes("crates/x/tests/a.rs", "// uses mod common; elsewhere"));
  assert.ok(!includes("crates/x/tests/a.rs", 'const S: &str = "mod common;";'));
  assert.ok(!includes("crates/x/tests/a.rs", "mod commonplace;", "mod other;"));
  // `#[path]` reaching the file itself or its directory's mod.rs.
  assert.ok(
    includes("crates/x/tests/a.rs", '#[path = "common/mod.rs"]', "mod shared;"),
  );
  assert.ok(
    includes(
      "crates/x/tests/a.rs",
      '#[path="../tests/common/mod.rs"] mod shared;',
    ),
  );
  assert.ok(
    !includes("crates/x/tests/a.rs", '#[path = "other/mod.rs"]', "mod shared;"),
  );
  assert.ok(
    rustIncludes(
      "crates/x/tests/a.rs",
      '#[path = "common/mod.rs"] mod shared;\n',
      "crates/x/tests/common/util.rs",
    ),
  );
  // A tests/<dir>/main.rs target owns every file under its directory.
  assert.ok(
    rustIncludes(
      "crates/x/tests/suite/main.rs",
      "",
      "crates/x/tests/suite/util.rs",
    ),
  );
  assert.ok(!rustIncludes("crates/x/tests/suite/main.rs", "", helper));
  assert.ok(
    rustIncludes(
      "crates/x/tests/suite/main.rs",
      '#[path = "../common/mod.rs"]\nmod common;\n',
      helper,
    ),
  );
  // The real importer of e2e_git's submodule: the root declaring it by
  // `#[path]`, not the other suites of its package.
  const submodule = "crates/buzz-test-client/tests/e2e_git/owner_boundaries.rs";
  assert.deepEqual(rustImporters(submodule), {
    importers: ["crates/buzz-test-client/tests/e2e_git.rs"],
    scanned: true,
  });
  // A binary's root is tests/<stem>.rs or tests/<dir>/main.rs; anything else
  // under tests/ is a module of one.
  for (const file of ["crates/x/tests/a.rs", "crates/x/tests/suite/main.rs"])
    assert.ok(rustTargetRoot(file), file);
  for (const file of [
    "crates/x/tests/common/mod.rs",
    "crates/x/tests/suite/util.rs",
    "crates/x/src/lib.rs",
    "crates/x/src/main.rs",
  ])
    assert.ok(!rustTargetRoot(file), file);
  // File modules resolve by cargo's conventions against the real tree: a
  // root's `mod common;` is tests/common/mod.rs, a non-root's `mod launch;`
  // is <stem>/launch.rs, a `#[path]` names its file, and a declaration in a
  // comment or one no file backs is left out.
  assert.deepEqual(
    rustModules(
      "crates/buzz-admin/tests/postgres_user_inventory.rs",
      "mod user_inventory_support;\n// mod missing;\nmod nowhere;\n",
    ),
    [
      {
        name: "user_inventory_support",
        file: "crates/buzz-admin/tests/user_inventory_support/mod.rs",
      },
    ],
  );

  assert.deepEqual(
    rustModules("crates/buzz-admin/src/media_backfill.rs", "mod report;\n"),
    [
      {
        name: "report",
        file: "crates/buzz-admin/src/media_backfill/report.rs",
      },
    ],
  );
  const wrapper = "crates/buzz-admin/tests/postgres_media_backfill.rs";
  assert.deepEqual(rustModules(wrapper, read(`../${wrapper}`)), [
    {
      name: "continuation_postgres_tests",
      file: "crates/buzz-admin/tests/media_backfill/continuation.rs",
    },
  ]);
  // The root's included tests are the module's, under its module name: the
  // names nextest lists for the postgres_media_backfill binary.
  const included = rustTests(
    read("../crates/buzz-admin/tests/media_backfill/continuation.rs"),
  );
  assert.ok(included.length > 0);
  assert.deepEqual(
    rustIncludedTests(wrapper, read(`../${wrapper}`)).map((test) => test.name),
    included.map((test) => `continuation_postgres_tests::${test.name}`),
  );
  assert.deepEqual(
    rustIncludedTests(
      "crates/buzz-test-client/tests/e2e_relay.rs",
      "mod common;\n",
    ),
    [],
  );
});

test("select, through its entry point, repeats the binaries including a changed helper", () => {
  // Reviewer probe on #8613: before, this produced an empty selection and
  // every repeat lane skipped.
  const support = "crates/buzz-admin/tests/user_inventory_support/mod.rs";
  const summaryRow =
    /\| crates\/buzz-admin\/tests\/user_inventory_support\/mod\.rs \| rust \| helper for: postgres_user_inventory: \d+ test\(s\) \|/;
  const helper = selectAppending([support]);
  assert.match(helper.summary, summaryRow);
  // One output per runner, as the workflow reads them.
  assert.deepEqual(Object.keys(helper.outputs), ["rust"]);
  const binaries = new Set(
    helper.outputs.rust.map((entry) => entry.split("::")[0]),
  );
  assert.deepEqual(
    [...binaries],
    ["crates/buzz-admin/tests/postgres_user_inventory.rs"],
  );
  assert.ok(helper.outputs.rust.length > 0);
  // Under Actions, the selector routes the summary and outputs to
  // $GITHUB_STEP_SUMMARY and $GITHUB_OUTPUT: the same selection arrives
  // there, and nothing on stdout.
  const routed = selectAppending([support], { github: true });
  assert.equal(routed.stdout, "");
  assert.match(routed.summary, summaryRow);
  assert.deepEqual(routed.outputs, helper.outputs);
  // Changed together, the helper and an importer select each test once.
  const both = selectAppending([
    support,
    "crates/buzz-admin/tests/postgres_user_inventory.rs",
  ]);
  assert.deepEqual(both.outputs.rust, [...new Set(both.outputs.rust)]);
  assert.deepEqual(both.outputs.rust.length, helper.outputs.rust.length);
  // A src/** file without test functions still selects nothing: the regular
  // lanes run what depends on it.
  const source = selectAppending(["crates/buzz-core/src/lib.rs"]);
  assert.match(
    source.summary,
    /\| crates\/buzz-core\/src\/lib\.rs \| rust \| no test functions \|/,
  );
  assert.deepEqual(source.outputs.rust, []);
});

test("Rust selection: a hunk inside a test selects it, elsewhere selects every runnable test; ignored tests never run", () => {
  const select = (text, options) =>
    selectRust(text, rustSource, { previous: rustSource, ...options });
  assert.deepEqual(select(diff([21, 1, 21, 1])), {
    lines: [19],
    names: ["tests::plain"],
  });
  // Inside an ignored test: owned, so not shared code, but nothing to run.
  assert.deepEqual(select(diff([28, 0, 29, 1])), { lines: [24], names: [] });
  // The code under test, a helper, or a deleted helper (attached to line 13)
  // can change every test.
  const whole = (reason) => ({
    whole: true,
    reason,
    names: ["tests::plain", "tests::postgres_tests::in_nested_module"],
  });
  assert.deepEqual(select(diff([4, 0, 5, 1])), whole("shared code changed"));
  assert.deepEqual(
    select(diff([21, 1, 21, 1], [14, 0, 15, 1])),
    whole("shared code changed"),
  );
  assert.deepEqual(select(diff([14, 3, 13, 0])), whole("shared code removed"));
  assert.deepEqual(
    select(diff([21, 1, 21, 1]), { added: true, previous: "" }),
    whole("new file"),
  );
  // Tests of the file modules an integration-test root declares ride along
  // with a whole selection, not with a hunk inside one of the root's own
  // tests; a root with no test of its own selects only them, and one with no
  // tests at all is not a test file.
  const included = [
    { name: "m::a", ignored: false },
    { name: "m::b", ignored: true },
  ];
  assert.deepEqual(select(diff([4, 0, 5, 1]), { included }), {
    ...whole("shared code changed"),
    names: [...whole().names, "m::a"],
  });
  assert.deepEqual(select(diff([21, 1, 21, 1]), { included }), {
    lines: [19],
    names: ["tests::plain"],
  });
  assert.deepEqual(selectRust(diff([1, 1, 1, 1]), "mod m;\n", { included }), {
    whole: true,
    reason: "shared code changed",
    names: ["m::a"],
  });
  assert.deepEqual(
    selectRust(diff([0, 0, 1, 1]), "mod m;\n", { added: true, included }),
    { whole: true, reason: "new file", names: ["m::a"] },
  );
  assert.equal(selectRust(diff([1, 1, 1, 1]), "fn main() {}\n"), undefined);
  assert.equal(cratePackage("crates/buzz-core/src/filter.rs"), "buzz-core");
});

test("hunks inside tests select those tests; shared code, new or unlisted files select the whole file", () => {
  const bodies = [
    { start: 10, end: 22, line: 10 },
    { start: 25, end: 37, line: 25 },
    { start: 38, end: 52, line: 40 },
  ];
  // The old file had the same tests, with a hook between the last two.
  const previous = [
    { start: 10, end: 22 },
    { start: 25, end: 37 },
    { start: 41, end: 55 },
  ];
  const select = (ranges, options) =>
    selectTests(ranges, bodies, { previous, ...options });
  // Edit inside one test, including its first and last lines.
  assert.deepEqual(select([hunk(12, 14)]), { lines: [10] });
  assert.deepEqual(select([hunk(10, 10)]), { lines: [10] });
  assert.deepEqual(select([hunk(22, 22)]), { lines: [10] });
  // A hunk across two adjacent bodies selects both, by their listed lines.
  assert.deepEqual(select([hunk(36, 39)]), { lines: [25, 40] });
  // A hunk that also covers the gap between tests, or lines after the last
  // test, touches shared code.
  for (const range of [hunk(22, 25), hunk(52, 53), hunk(400, 405)])
    assert.deepEqual(select([range]), {
      whole: true,
      reason: "shared code changed",
    });
  // Several hunks accumulate distinct tests in file order.
  assert.deepEqual(select([hunk(41, 41), hunk(11, 11), hunk(12, 12)]), {
    lines: [10, 40],
  });
  // Replacing lines inside a test, or deleting some of them (attached to the
  // preceding line), selects that test when the old lines were its own.
  assert.deepEqual(select([hunk(30, 31, { start: 30, end: 32 })]), {
    lines: [25],
  });
  assert.deepEqual(select([hunk(30, 30, { start: 31, end: 32 })]), {
    lines: [25],
  });
  // Deleting the hook that followed the second test attaches to that test's
  // closing line, but the removed lines were never a test's.
  assert.deepEqual(select([hunk(37, 37, { start: 38, end: 40 })]), {
    whole: true,
    reason: "shared code removed",
  });
  // Deletion at the top of the file (line 0) and edits before the first test
  // fall back to the whole file.
  assert.deepEqual(select([hunk(0, 0, { start: 1, end: 1 })]), {
    whole: true,
    reason: "shared code removed",
  });
  assert.deepEqual(select([hunk(12, 12), hunk(3, 3)]), {
    whole: true,
    reason: "shared code changed",
  });
  assert.deepEqual(select([hunk(12, 12)], { added: true }), {
    whole: true,
    reason: "new file",
  });
  assert.deepEqual(selectTests([hunk(12, 12)], []), {
    whole: true,
    reason: "no tests listed",
  });
  // Without old-side calls, every removal is shared code.
  assert.deepEqual(
    selectTests([hunk(30, 30, { start: 31, end: 32 })], bodies),
    { whole: true, reason: "shared code removed" },
  );
});

test("nextest's JUnit classname is the binary id its list reports", () => {
  // Captured from cargo-nextest 0.9.136 on one buzz-core test: `cargo nextest
  // list -p buzz-core --lib -E 'test(=kind::tests::no_duplicate_kind_values)'
  // --message-format json` (trimmed to the matching testcase) and the
  // target/nextest/flake/junit.xml of `cargo nextest run --profile flake` with
  // the same arguments. repeatRust keys expectations as `<binary-id> <name>`
  // from the list and reads statuses as `<classname> <name>` from the report,
  // so the two must agree.
  const list = {
    "rust-suites": {
      "buzz-core": {
        "package-name": "buzz-core",
        "binary-id": "buzz-core",
        "binary-name": "buzz_core",
        kind: "lib",
        status: "listed",
        testcases: {
          "kind::tests::no_duplicate_kind_values": {
            kind: "test",
            ignored: false,
            "filter-match": { status: "matches" },
          },
        },
      },
    },
  };
  const junit = [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<testsuites name="nextest-run" tests="1" failures="0" errors="0" uuid="01abf963-07b0-46d9-8f00-e212969d85a8" timestamp="2026-10-27T00:32:44.093+11:00" time="0.042">',
    '    <testsuite name="buzz-core" tests="1" disabled="0" errors="0" failures="0">',
    '        <testcase name="kind::tests::no_duplicate_kind_values" classname="buzz-core" timestamp="2026-10-27T00:32:44.094+11:00" time="0.040">',
    "        </testcase>",
    "    </testsuite>",
    "</testsuites>",
    "",
  ].join("\n");
  const expected = Object.entries(list["rust-suites"]).flatMap(
    ([binary, suite]) =>
      Object.keys(suite.testcases).map((name) => `${binary} ${name}`),
  );
  assert.deepEqual(
    parseJunit(junit),
    new Map(expected.map((test) => [test, "passed"])),
  );
});

test("reports give per-test statuses per iteration", () => {
  assert.deepEqual(
    parseJunit(
      [
        '<?xml version="1.0" encoding="UTF-8"?>',
        '<testsuites name="nextest-run">',
        '<testsuite name="buzz-core" tests="3">',
        '<testcase name="filter::tests::a" classname="buzz-core" time="0.1"/>',
        '<testcase name="filter::tests::b &lt;x&gt;" classname="buzz-core" time="0.1">',
        '<failure type="test failure">assertion `left == right` failed</failure>',
        "</testcase>",
        '<testcase name="filter::tests::c" classname="buzz-core"><skipped/></testcase>',
        "</testsuite>",
        '<testsuite name="buzz-core::e2e" tests="1">',
        '<testcase name="d" classname="buzz-core::e2e" time="0.1"><error/></testcase>',
        "</testsuite>",
        "</testsuites>",
      ].join("\n"),
    ),
    new Map([
      ["buzz-core filter::tests::a", "passed"],
      ["buzz-core filter::tests::b <x>", "failed"],
      ["buzz-core filter::tests::c", "skipped"],
      ["buzz-core::e2e d", "failed"],
    ]),
  );
});

test("repeat invocations mirror the lanes they stand in for", () => {
  // nextest reads its config from the workspace root, whose flake profile
  // must keep retries off.
  assert.match(
    read("../.config/nextest.toml"),
    /^\[profile\.flake\]\n(?:#.*\n)*retries = 0\nfail-fast = false\n\n\[profile\.flake\.junit\]\npath = "junit\.xml"\n/m,
  );
  // The infrastructure exclusion mirrors the postgres-ci default-filter.
  for (const predicate of [
    "test(/postgres_tests::/)",
    "binary(/^postgres_/)",
    "test(/(^|::)external_infra[^:]*::/)",
  ])
    assert.ok(read("../.config/nextest.toml").includes(predicate), predicate);
  // Feature graphs mirror the Justfile recipes the regular lanes run: every
  // package test-unit runs under a feature, in each graph it runs there.
  const justfile = read("../Justfile");
  const nextestToml = read("../.config/nextest.toml");
  const runsWorkspaceUnit =
    /^ +cargo nextest run --workspace --profile unit-ci$/m.test(justfile);
  const graphs = {};
  for (const [, crate, features] of justfile.matchAll(
    /^ +cargo nextest run -p ([\w-]+)(?: --features ([\w,-]+))?$/gm,
  )) {
    graphs[crate] ??= [];
    if (
      runsWorkspaceUnit &&
      features &&
      !nextestToml.includes(`not package(${crate})`) &&
      !graphs[crate].some((g) => g.features.length === 0)
    ) {
      graphs[crate].push({ features: [] });
    }
    graphs[crate].push({ features: features?.split(",") ?? [] });
  }
  // The workspace unit run also enables reqwest through the relay dependency
  // and slack-zip through the CLI dependency.
  if (runsWorkspaceUnit) {
    assert.match(
      read("../crates/buzz-relay/Cargo.toml"),
      /^buzz-workflow = \{ workspace = true, features = \["reqwest"\] \}$/m,
    );
    graphs["buzz-workflow"] = [{ features: ["reqwest"] }];
    assert.match(
      read("../crates/buzz-cli/Cargo.toml"),
      /^buzz-import = \{ workspace = true, features = \["slack-zip"\] \}$/m,
    );
    graphs["buzz-import"] = [{ features: ["slack-zip"] }];
  }
  assert.deepEqual(
    rustFeatureGraphs,
    Object.fromEntries(
      Object.entries(graphs).filter(([, list]) =>
        list.some(({ features }) => features.length),
      ),
    ),
  );
  const flake = read("../.github/workflows/_ci-flake.yml");
  assert.equal(ITERATIONS, 10);
  for (const runner of runners)
    assert.ok(
      flake.includes(`flake-check.mjs ${runner} --iterations=10 $SELECTED`),
      runner,
    );
  // The lanes are advisory: ci.yml calls the workflow on pull requests only,
  // and no required gate depends on it.
  const ci = read("../.github/workflows/ci.yml");
  assert.match(
    ci,
    /^ {2}flake-check:\n(?: {4}.*\n)*? {4}if: github\.event_name == 'pull_request'\n(?: {4}.*\n)*? {4}uses: \$\/\.github\/workflows\/_ci-flake\.yml\n/m,
  );
  assert.doesNotMatch(ci, /needs: \[[^\]]*flake/);
});

// The repeat, through its entry point, in a scratch tree holding the script
// and the packages its entries name, with a fake `cargo` on PATH listing
// `tests` ({pkg, binary, binaryName, name, feature?, ignored?, failsWith?}; a
// feature test only under that feature) and passing every test a run selects
// but one failing in the graph enabling its `failsWith` feature.
function repeatWithFakeCargo(entries, tests) {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), "flake-repeat-")));
  try {
    mkdirSync(join(dir, "scripts"));
    copyFileSync(
      join(root, "scripts/flake-check.mjs"),
      join(dir, "scripts/flake-check.mjs"),
    );
    for (const [crateDir, name] of [
      ["crates/buzz-workflow", "buzz-workflow"],
      ["crates/buzz-push-gateway", "buzz-push-gateway"],
    ]) {
      mkdirSync(join(dir, crateDir, "src"), { recursive: true });
      writeFileSync(
        join(dir, crateDir, "Cargo.toml"),
        `[package]\nname = "${name}"\n`,
      );
      writeFileSync(join(dir, crateDir, "src/lib.rs"), "");
    }
    mkdirSync(join(dir, "bin"));
    writeFileSync(
      join(dir, "fake-cargo.mjs"),
      `import { appendFileSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
const args = process.argv.slice(2);
appendFileSync(process.env.FAKE_CARGO_LOG, JSON.stringify(args) + "\\n");
const value = (flag) => args[args.indexOf(flag) + 1];
const features = args.includes("--features") ? value("--features").split(",") : [];
const tests = JSON.parse(process.env.FAKE_CARGO_TESTS).filter(
  (test) => test.pkg === value("-p") && (!test.feature || features.includes(test.feature)),
);
if (args[1] === "list") {
  const suites = {};
  for (const test of tests) {
    suites[test.binary] ??= { "binary-name": test.binaryName, testcases: {} };
    suites[test.binary].testcases[test.name] = {
      ignored: Boolean(test.ignored),
      "filter-match": test.ignored ? { status: "mismatch", reason: "ignored" } : { status: "matches" },
    };
  }
  process.stdout.write(JSON.stringify({ "rust-suites": suites }));
} else {
  const junit = "target/nextest/flake/junit.xml";
  mkdirSync(dirname(junit), { recursive: true });
  const cases = [...value("-E").matchAll(/binary_id\\(=([^)]+)\\) & test\\(=([^)]+)\\)/g)];
  const fails = ([, binary, name]) =>
    tests.some((test) => test.binary === binary && test.name === name && features.includes(test.failsWith));
  writeFileSync(junit, "<testsuites>" + cases.map((match) => '<testcase name="' + match[2] + '" classname="' + match[1] + '">' + (fails(match) ? "<failure/>" : "") + "</testcase>").join("") + "</testsuites>");
  if (cases.some(fails)) process.exitCode = 100;
}
`,
    );
    writeFileSync(
      join(dir, "bin/cargo"),
      `#!/bin/sh\nexec "${process.execPath}" "${join(dir, "fake-cargo.mjs")}" "$@"\n`,
      { mode: 0o755 },
    );
    const { GITHUB_STEP_SUMMARY, GITHUB_OUTPUT, ...inherited } = process.env;
    const log = join(dir, "cargo.log");
    const summary = join(dir, "summary.md");
    writeFileSync(summary, "");
    const result = spawnSync(
      process.execPath,
      [
        join(dir, "scripts/flake-check.mjs"),
        "rust",
        "--iterations=2",
        ...entries,
      ],
      {
        cwd: dir,
        encoding: "utf8",
        env: {
          ...inherited,
          PATH: `${join(dir, "bin")}:${process.env.PATH}`,
          GITHUB_STEP_SUMMARY: summary,
          FAKE_CARGO_LOG: log,
          FAKE_CARGO_TESTS: JSON.stringify(tests),
        },
      },
    );
    assert.equal(result.signal, null, result.stderr);
    return {
      status: result.status,
      summary: readFileSync(summary, "utf8"),
      calls: readFileSync(log, "utf8")
        .trim()
        .split("\n")
        .map((line) => JSON.parse(line)),
    };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test("feature-gated Rust tests repeat in every graph the regular lanes test them in, and unlisted ones fail the lane", () => {
  // Reviewer probes on #8613: the repeat listed only the default graph, so a
  // selected `#[cfg(feature = …)]` test was dropped and the lane passed as
  // "nothing to repeat"; then it repeated each test in the first graph listing
  // it alone, so a changed `#[cfg(feature = …)]` arm inside a test the default
  // graph lists too was never compiled, and the lane passed.
  const features = (call) =>
    call.includes("--features") ? call[call.indexOf("--features") + 1] : "";
  const targets = (call) =>
    call.filter((arg) => arg === "--lib" || arg === "--bins").join(" ");
  const flags = {
    pkg: "buzz-workflow",
    binary: "buzz-workflow",
    binaryName: "buzz_workflow",
  };
  const root = repeatWithFakeCargo(
    [
      "crates/buzz-workflow/src/lib.rs::tests::plain",
      "crates/buzz-workflow/src/http.rs::tests::null_events",
    ],
    [
      { ...flags, name: "tests::plain" },
      {
        ...flags,
        name: "http::tests::null_events",
        feature: "reqwest",
      },
    ],
  );
  assert.equal(root.status, 0, root.summary);
  // buzz-workflow is only tested with reqwest, so it is listed and run in
  // that graph alone.
  assert.deepEqual(
    root.calls.map((call) => [call[1], features(call)]),
    [
      ["list", "reqwest"],
      ["run", "reqwest"],
      ["run", "reqwest"],
    ],
  );
  assert.match(
    root.summary,
    /## Flake check \(Rust\): 0 of 2 iterations failed/,
  );
  assert.match(
    root.summary,
    /\| buzz-workflow http::tests::null_events \[reqwest\] \| ✅ \| ✅ \| 0\/2 \|/,
  );
  assert.match(
    root.summary,
    /\| buzz-workflow tests::plain \[reqwest\] \| ✅ \| ✅ \| 0\/2 \|/,
  );

  // buzz-push-gateway is tested without and with personal-dev-app-attest, and
  // config.rs's attestation_environment_is_explicit_and_build_gated asserts
  // differently in each: it repeats in both graphs, and a change breaking only
  // the feature's arm fails the lane on that graph's row while the default
  // graph's row passes.
  const gateway = {
    pkg: "buzz-push-gateway",
    binary: "buzz-push-gateway",
    binaryName: "buzz_push_gateway",
  };
  const gated = repeatWithFakeCargo(
    [
      "crates/buzz-push-gateway/src/config.rs::tests::attestation_environment_is_explicit_and_build_gated",
    ],
    [
      {
        ...gateway,
        name: "config::tests::attestation_environment_is_explicit_and_build_gated",
        failsWith: "personal-dev-app-attest",
      },
    ],
  );
  assert.equal(gated.status, 1, gated.summary);
  assert.deepEqual(
    gated.calls.map((call) => [call[1], features(call)]),
    [
      ["list", ""],
      ["list", "personal-dev-app-attest"],
      ["run", ""],
      ["run", "personal-dev-app-attest"],
      ["run", ""],
      ["run", "personal-dev-app-attest"],
    ],
  );
  assert.match(
    gated.summary,
    /## Flake check \(Rust\): 2 of 2 iterations failed/,
  );
  assert.match(
    gated.summary,
    /\| buzz-push-gateway config::tests::attestation_environment_is_explicit_and_build_gated \| ✅ \| ✅ \| 0\/2 \|/,
  );
  assert.match(
    gated.summary,
    /\| buzz-push-gateway config::tests::attestation_environment_is_explicit_and_build_gated \[personal-dev-app-attest\] \| ❌ \| ❌ \| 2\/2 \|/,
  );

  // In a package tested in several graphs, a test listed in both repeats in
  // both, a feature test in its feature's graph, and one no graph lists fails
  // the lane by name while the rest still repeat. An ignored test is
  // excluded, not unlisted.
  const gatewayTests = [
    { ...gateway, name: "tests::plain" },
    { ...gateway, name: "tests::skipped", ignored: true },
    {
      ...gateway,
      name: "attest::tests::gated_only",
      feature: "personal-dev-app-attest",
    },
  ];
  const mixed = repeatWithFakeCargo(
    [
      "crates/buzz-push-gateway/src/lib.rs::tests::plain",
      "crates/buzz-push-gateway/src/lib.rs::tests::skipped",
      "crates/buzz-push-gateway/src/attest.rs::tests::gated_only",
      "crates/buzz-push-gateway/src/lib.rs::tests::macos_only",
    ],
    gatewayTests,
  );
  assert.equal(mixed.status, 1, mixed.summary);
  assert.deepEqual(
    mixed.calls.map((call) => [call[1], features(call), targets(call)]),
    [
      ["list", "", "--lib --bins"],
      ["list", "personal-dev-app-attest", "--lib --bins"],
      ["run", "", "--lib --bins"],
      ["run", "personal-dev-app-attest", "--lib --bins"],
      ["run", "", "--lib --bins"],
      ["run", "personal-dev-app-attest", "--lib --bins"],
    ],
  );
  assert.match(
    mixed.summary,
    /## Flake check \(Rust\): 1 selected test\(s\) not listed\n[^#]*- `crates\/buzz-push-gateway\/src\/lib\.rs::tests::macos_only`\n/,
  );
  assert.doesNotMatch(mixed.summary, /skipped`/);
  assert.match(
    mixed.summary,
    /## Flake check \(Rust\): 0 of 2 iterations failed/,
  );
  for (const row of [
    "attest::tests::gated_only [personal-dev-app-attest]",
    "tests::plain",
    "tests::plain [personal-dev-app-attest]",
  ])
    assert.ok(
      mixed.summary.includes(`| buzz-push-gateway ${row} | ✅ | ✅ | 0/2 |`),
      row,
    );
  assert.doesNotMatch(mixed.summary, /gated_only \|/);

  // A selection of only ignored tests is excluded, and passes as such; one
  // of only unlisted tests fails without running anything.
  const ignored = repeatWithFakeCargo(
    ["crates/buzz-push-gateway/src/lib.rs::tests::skipped"],
    gatewayTests,
  );
  assert.equal(ignored.status, 0, ignored.summary);
  assert.match(ignored.summary, /## Flake check \(Rust\): nothing to repeat/);
  const unlisted = repeatWithFakeCargo(
    ["crates/buzz-push-gateway/src/lib.rs::tests::macos_only"],
    gatewayTests,
  );
  assert.equal(unlisted.status, 1, unlisted.summary);
  assert.deepEqual(
    unlisted.calls.map((call) => call[1]),
    ["list", "list"],
  );
  assert.doesNotMatch(unlisted.summary, /nothing to repeat/);
});

test("select repeats every binary sharing a helper and the tests a root includes", () => {
  // A throwaway repository: binaries a and b both import tests/common, and b
  // gets its only test through a module it includes by `#[path]`.
  const repo = mkdtempSync(join(tmpdir(), "flake-fixture-"));
  const files = {
    "scripts/flake-check.mjs": read("./flake-check.mjs"),
    "crates/fx/Cargo.toml": '[package]\nname = "fx"\n',
    "crates/fx/src/lib.rs": "pub fn x() {}\n",
    "crates/fx/tests/common/mod.rs": "pub fn helper() -> u8 {\n    1\n}\n",
    "crates/fx/tests/a.rs":
      "mod common;\n\n#[test]\nfn a_uses_helper() {\n    assert_eq!(common::helper(), 1);\n}\n",
    "crates/fx/tests/b.rs":
      'mod common;\n#[path = "b_cases/cases.rs"]\nmod cases;\n',
    "crates/fx/tests/b_cases/cases.rs":
      "#[test]\nfn b_included() {\n    assert_eq!(super::common::helper(), 1);\n}\n",
  };
  const run = (args, options = {}) =>
    execFileSync(args[0], args.slice(1), {
      cwd: repo,
      encoding: "utf8",
      ...options,
    });
  const gitIn = (...args) =>
    run([
      "git",
      "-c",
      "user.name=fixture",
      "-c",
      "user.email=f@x",
      "-c",
      "commit.gpgsign=false",
      ...args,
    ]);
  try {
    for (const [file, text] of Object.entries(files)) {
      mkdirSync(join(repo, file, ".."), { recursive: true });
      writeFileSync(join(repo, file), text);
    }
    gitIn("init", "-q");
    gitIn("add", "-A");
    gitIn("commit", "-qm", "fixture", "--no-verify");
    const select = (file) => {
      appendFileSync(join(repo, file), "// edit\n");
      gitIn("add", "-A");
      const tree = gitIn("write-tree").trim();
      gitIn("reset", "-q", "--hard");
      const { GITHUB_STEP_SUMMARY, GITHUB_OUTPUT, ...env } = process.env;
      const out = run(
        [process.execPath, "scripts/flake-check.mjs", "select", "HEAD", tree],
        { env },
      );
      return out
        .match(/^rust=(.*)$/m)[1]
        .split(" ")
        .filter(Boolean);
    };
    assert.deepEqual(select("crates/fx/tests/common/mod.rs"), [
      "crates/fx/tests/a.rs::a_uses_helper",
      "crates/fx/tests/b.rs::cases::b_included",
    ]);
    assert.deepEqual(select("crates/fx/tests/b.rs"), [
      "crates/fx/tests/b.rs::cases::b_included",
    ]);
  } finally {
    rmSync(repo, { recursive: true, force: true });
  }
});

test("Rust tests behind another OS's cfg never run on the Linux runner", () => {
  const source = [
    '#[cfg(target_os = "macos")]',
    "#[test]",
    "fn mac_only() {}",
    "",
    '#[cfg(target_os = "linux")]',
    "#[test]",
    "fn linux_only() {}",
    "",
  ].join("\n");
  assert.deepEqual(
    rustTests(source).map(({ name, ignored }) => [name, ignored]),
    [
      ["mac_only", true],
      ["linux_only", false],
    ],
  );
});
