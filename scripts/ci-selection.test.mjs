import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import {
  existsSync,
  mkdtempSync,
  mkdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { after, test } from "node:test";
import { promisify } from "node:util";

const workflow = readFileSync(
  new URL("../.github/workflows/ci.yml", import.meta.url),
  "utf8",
);
const scratch = mkdtempSync(join(tmpdir(), "buzz-ci-selection-"));
after(() => rmSync(scratch, { recursive: true, force: true }));
const actionSha = workflow.match(/uses: dorny\/paths-filter@([a-f0-9]{40})/)[1];
const filters = workflow
  .match(/ {10}filters: \|\n([\s\S]*?)(?= {6}- name:)/)[1]
  .split("\n")
  .map((line) => line.slice(12))
  .join("\n");
// GitHub-hosted runners prepare pinned actions beside RUNNER_TEMP before any
// steps run. Reuse that bundle, without another download in the selection gate.
// Locally, point PATHS_FILTER_ACTION at dist/index.js from the pinned action.
const actionPath =
  process.env.PATHS_FILTER_ACTION ||
  (process.env.RUNNER_TEMP &&
    join(
      process.env.RUNNER_TEMP,
      "..",
      "_actions",
      "dorny",
      "paths-filter",
      actionSha,
      "dist",
      "index.js",
    ));
assert.ok(
  actionPath && existsSync(actionPath),
  `Set PATHS_FILTER_ACTION to the local dist/index.js from dorny/paths-filter@${actionSha}`,
);
async function select(paths, pullRequest = false, apiStatus = 200) {
  const repo = mkdtempSync(join(scratch, "repo-"));
  const git = (...args) =>
    execFileSync("git", args, { cwd: repo, stdio: "pipe", timeout: 10000 });
  git("init", "-q");
  // Fixture repositories must not inherit developer machine hooks.
  mkdirSync(join(repo, "empty-hooks"));
  git("config", "core.hooksPath", join(repo, "empty-hooks"));
  git(
    "-c",
    "user.name=CI fixture",
    "-c",
    "user.email=ci@example.com",
    "-c",
    "commit.gpgsign=false",
    "commit",
    "-q",
    "--allow-empty",
    "-m",
    "fixture",
    "-s",
  );
  for (const path of paths) {
    mkdirSync(dirname(join(repo, path)), { recursive: true });
    writeFileSync(join(repo, path), "fixture\n");
  }
  git("add", ".");
  let server;
  let apiUrl;
  const eventPath = join(scratch, `event-${repo.split("/").pop()}.json`);
  if (pullRequest) {
    const commit = (message) =>
      git(
        "-c",
        "user.name=CI fixture",
        "-c",
        "user.email=ci@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        message,
        "-s",
      );
    const base = git("rev-parse", "HEAD").toString().trim();
    commit("PR documentation or code");
    const head = git("rev-parse", "HEAD").toString().trim();
    git("checkout", "-qb", "upstream", base);
    const upstreamPath = "web/src/upstream-only.ts";
    mkdirSync(dirname(join(repo, upstreamPath)), { recursive: true });
    writeFileSync(join(repo, upstreamPath), "upstream change\n");
    git("add", upstreamPath);
    commit("Unrelated upstream web change");
    git(
      "-c",
      "user.name=CI fixture",
      "-c",
      "user.email=ci@example.com",
      "-c",
      "commit.gpgsign=false",
      "merge",
      "--no-ff",
      "-m",
      "Synthetic merge",
      head,
    );
    git("checkout", "--detach");
    writeFileSync(
      eventPath,
      JSON.stringify({
        pull_request: {
          number: 7809,
          changed_files: paths.length,
          base: { sha: base },
          head: { sha: head },
        },
        repository: { default_branch: "main" },
      }),
    );
    // Serve the PR file list, which intentionally excludes the newer base's code.
    server = createServer((request, response) => {
      assert.equal(
        request.url,
        "/repos/block/buzz/pulls/7809/files?per_page=100",
      );
      response.setHeader("Content-Type", "application/json");
      if (apiStatus !== 200) {
        response.writeHead(apiStatus);
        response.end(JSON.stringify({ message: "Fixture access denied" }));
        return;
      }
      response.end(
        JSON.stringify(
          paths
            .slice(0, 3000)
            .map((filename) => ({ filename, status: "added" })),
        ),
      );
    });
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    apiUrl = `http://127.0.0.1:${server.address().port}`;
  }
  const output = join(repo, "action-output");
  writeFileSync(output, "");
  try {
    await promisify(execFile)(process.execPath, [actionPath], {
      cwd: repo,
      encoding: "utf8",
      timeout: 30000,
      env: {
        ...process.env,
        INPUT_BASE: pullRequest ? "" : "HEAD",
        INPUT_FILTERS: filters,
        // Resolve the workflow's token expression to a fixture token. Removing
        // it must reproduce the contaminated git comparison in the PR fixture.
        INPUT_TOKEN:
          pullRequest && /token: \$\{\{ github\.token \}\}/.test(workflow)
            ? "fixture-token"
            : "",
        INPUT_REF: "",
        GITHUB_EVENT_NAME: pullRequest ? "pull_request" : "",
        GITHUB_EVENT_PATH: pullRequest ? eventPath : "",
        GITHUB_REPOSITORY: "block/buzz",
        GITHUB_API_URL: apiUrl || "https://api.github.com",
        GITHUB_OUTPUT: output,
        "INPUT_PREDICATE-QUANTIFIER":
          workflow.match(/predicate-quantifier: ['"]?([\w-]+)/)?.[1] ?? "some",
      },
    });
  } finally {
    if (server) await new Promise((resolve) => server.close(resolve));
  }
  const rawOutputs = Object.fromEntries(
    [
      ...readFileSync(output, "utf8").matchAll(
        /^(rust|git-gate|web|schema)<<([^\n]+)\n(true|false)\n\2/gm,
      ),
    ].map(([, key, , value]) => [key, value]),
  );
  const selectedOutput = join(repo, "selected-output");
  await promisify(execFile)(
    process.execPath,
    [new URL("./ci-runtime-selection.mjs", import.meta.url).pathname],
    {
      env: {
        ...process.env,
        FILTER_OUTPUTS: JSON.stringify(rawOutputs),
        GITHUB_EVENT_NAME: pullRequest ? "pull_request" : "push",
        GITHUB_EVENT_PATH: eventPath,
        GITHUB_OUTPUT: selectedOutput,
      },
      timeout: 10000,
    },
  );
  return Object.fromEntries(
    readFileSync(selectedOutput, "utf8")
      .trim()
      .split("\n")
      .map((line) => line.split("=")),
  );
}
const scenarios = [
  [
    "clients workflow",
    [".github/workflows/_ci-clients.yml"],
    ["rust", "web"],
  ],
  ["relay", ["crates/buzz-relay/src/main.rs"], ["rust"]],
  ["Git gate", ["crates/buzz-git-gate/src/lib.rs"], ["git-gate", "rust"]],
  ["Git gate script", ["scripts/verify-git-gate.sh"], ["git-gate", "rust"]],
  ["Verus pin", ["bin/.verus-0.2026.10.04.426d8b0.pkg"], ["git-gate", "rust"]],
  ["Cargo lock", ["Cargo.lock"], ["git-gate", "rust"]],
  ["toolchain", ["rust-toolchain.toml"], ["git-gate", "rust"]],
  ["Rust workflow", [".github/workflows/_ci-rust.yml"], ["git-gate", "rust"]],
  ["SQLx boundary guard", ["scripts/check-sqlx-boundary.py"], ["rust"]],
  ["migration", ["migrations/123.sql"], ["rust"]],
  [
    "shared workflow",
    [".github/workflows/ci.yml"],
    ["git-gate", "rust", "schema", "web"],
  ],
  ["Justfile", ["Justfile"], ["git-gate", "rust", "web"]],
  ["CI apt retry", ["scripts/ci-apt-retry.sh"], ["rust", "web"]],
  [
    "CI Hermit retry",
    ["scripts/ci-hermit-retry.sh"],
    ["git-gate", "rust", "schema", "web"],
  ],
  [
    "CI setup action",
    [".github/actions/setup/action.yml"],
    ["git-gate", "rust", "schema", "web"],
  ],
  ["integration services", ["docker-compose.yml"], ["rust"]],
  ["CI integration images", ["docker-compose.ci.yml"], ["rust"]],
  ["web", ["web/src/main.tsx"], ["web"]],
  ["documentation", ["README.md"], []],
  [
    "incident documentation",
    ["CONTEXT.md", "docs/mobile-push-suppression.md", "VISION_MOBILE.md"],
    [],
  ],
  [
    "nested docs directory",
    ["docs/mobile/design.md", "docs/nips/NIP-FI.md"],
    [],
  ],
  ["crate Markdown", ["crates/buzz-cli/README.md"], ["rust"]],
  ["web Markdown", ["web/docs/design.md"], ["web"]],
  ["schema Markdown", ["schema/README.md"], ["rust", "schema"]],
  ["schema", ["schema/tables/public/channels.sql"], ["rust", "schema"]],
  [
    "push gateway schema",
    ["crates/buzz-push-gateway/schema/tables/public/devices.sql"],
    ["rust", "schema"],
  ],
  [
    "webhook gateway schema",
    ["crates/buzz-webhook-gateway/schema/schema.sql"],
    ["rust", "schema"],
  ],
  ["pg-sprite pin", ["bin/.pg-sprite-0.5.12.pkg"], ["schema"]],
  ["schema plan review", ["scripts/schema-plan.mjs"], ["schema"]],
  ["migration Markdown", ["migrations/README.md"], ["rust"]],
  [
    "mixed documentation and web",
    ["VISION_MOBILE.md", "docs/mobile/design.md", "web/src/main.tsx"],
    ["web"],
  ],
  [
    "mixed documentation and relay",
    ["docs/relay/design.md", "crates/buzz-relay/src/lib.rs"],
    ["rust"],
  ],
];
for (const [name, paths, expected] of scenarios) {
  test(`real paths-filter: ${name}`, async () => {
    const outputs = await select(paths);
    assert.equal(Object.keys(outputs).length, 4);
    assert.deepEqual(
      Object.keys(outputs)
        .filter((key) => outputs[key] === "true")
        .sort(),
      expected.sort(),
    );
  });
}

// Each workspace member's manifest and source must select the Rust lane, so
// its tests, clippy and the SQLx boundary check run when it changes. A
// manifest-only edit is the one the SQLx check exists to catch. The members
// come from the root Cargo.toml, and the real paths-filter does the matching:
// its `*` stops at `/`, unlike a shell-style glob.
test("real paths-filter: every workspace member selects rust", async () => {
  const manifest = readFileSync(
    new URL("../Cargo.toml", import.meta.url),
    "utf8",
  );
  const members = [
    ...manifest.match(/^members = \[([^\]]*)\]/m)[1].matchAll(/"([^"]+)"/g),
  ].map(([, member]) => member);
  assert.ok(members.includes("examples/countdown-bot"));
  for (const member of members) {
    assert.ok(!/[*?[]/.test(member), `expand the member glob ${member}`);
  }
  await Promise.all(
    members
      .flatMap((member) => [`${member}/Cargo.toml`, `${member}/src/lib.rs`])
      .map(async (path) => {
        const outputs = await select([path]);
        assert.equal(outputs.rust, "true", `${path} does not select rust`);
      }),
  );
});

for (const [name, paths, expected] of [
  [
    "docs-only",
    ["CONTEXT.md", "docs/mobile-push-suppression.md", "VISION_MOBILE.md"],
    [],
  ],
  [
    "mixed web and Markdown",
    ["CONTEXT.md", "web/src/main.tsx"],
    ["web"],
  ],
]) {
  test(`PR file list ignores newer base changes: ${name}`, async () => {
    const outputs = await select(paths, true);
    assert.equal(Object.keys(outputs).length, 4);
    assert.deepEqual(
      Object.keys(outputs)
        .filter((key) => outputs[key] === "true")
        .sort(),
      expected.sort(),
    );
  });
}

// The proof runs inside the Unit Tests job, which runs only when rust is
// selected, so a git-gate path that does not also select rust proves nothing.
test("real paths-filter: every git-gate path selects rust", async () => {
  const patterns = [
    ...filters.match(/^git-gate:\n((?: {2}- .+\n)+)/m)[1].matchAll(/'([^']+)'/g),
  ].map(([, pattern]) => pattern);
  assert.ok(patterns.includes("crates/buzz-git-gate/**"));
  await Promise.all(
    patterns.map(async (pattern) => {
      const path = pattern.replace("**", "a/b").replace("*", "x");
      const outputs = await select([path]);
      assert.equal(outputs["git-gate"], "true", `${path} does not select git-gate`);
      assert.equal(outputs.rust, "true", `${path} does not select rust`);
    }),
  );
});

// A PR fetches and runs Verus only when git-gate selected it; main always does.
test("Verus steps run on push or a git-gate selection only", () => {
  const rust = readFileSync(
    new URL("../.github/workflows/_ci-rust.yml", import.meta.url),
    "utf8",
  );
  for (const step of ["Fetch Verus", "Verify Git gate"]) {
    assert.match(
      rust,
      new RegExp(
        `- name: ${step}\\n {8}if: github\\.event_name == 'push' \\|\\| inputs\\.git_gate\\n`,
      ),
      step,
    );
  }
  assert.equal(rust.match(/inputs\.git_gate/g).length, 2);
  for (const job of ["rust", "rust-cross-compile-domain"]) {
    const call = workflow.match(new RegExp(`^  ${job}:\\n([\\s\\S]*?)(?=^  [\\w-]+:)`, "m"))[1];
    assert.match(
      call,
      /git_gate: \$\{\{ needs\.changes\.outputs\.git-gate == 'true' \}\}/,
      job,
    );
  }
});

test("workflow consumes guarded selection outputs", () => {
  const outputs = workflow.match(/ {4}outputs:\n([\s\S]*?) {4}steps:/)[1];
  for (const key of ["rust", "git-gate", "web"]) {
    assert.ok(outputs.includes(`steps.selection.outputs.${key}`));
  }
  assert.match(
    workflow,
    /id: selection\n {8}env:\n {10}FILTER_OUTPUTS: \$\{\{ toJSON\(steps.filter.outputs\) \}\}\n {8}run: node scripts\/ci-runtime-selection.mjs/,
  );
});
for (const count of [2999, 3000, 3001]) {
  test(`PR file-list ceiling: ${count} changed files`, async () => {
    const paths = Array.from(
      { length: Math.min(count, 3000) },
      (_, i) => `docs/file-${i}.md`,
    );
    if (count > 3000) paths.push("web/src/omitted-by-api.ts");
    const outputs = await select(paths, true);
    for (const value of Object.values(outputs)) {
      assert.equal(value, count >= 3000 ? "true" : "false");
    }
  });
}

test("PR API denial fails path selection instead of reporting no changes", async () => {
  await assert.rejects(select(["README.md"], true, 403), (error) => {
    assert.equal(error.code, 1);
    assert.match(error.stdout + error.stderr, /Fixture access denied/);
    return true;
  });
});

test("merge queue selects every suite without path filter outputs", () => {
  assert.match(
    workflow,
    /id: filter\n {8}if: github\.event_name != 'merge_group'\n/,
  );
  const output = join(scratch, "merge-group-output");
  writeFileSync(output, "");
  execFileSync(
    process.execPath,
    [new URL("./ci-runtime-selection.mjs", import.meta.url).pathname],
    {
      env: {
        ...process.env,
        FILTER_OUTPUTS: "{}",
        GITHUB_EVENT_NAME: "merge_group",
        GITHUB_OUTPUT: output,
      },
    },
  );
  assert.equal(
    readFileSync(output, "utf8"),
    "rust=true\ngit-gate=true\nweb=true\nschema=true\n",
  );
});
