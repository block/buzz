#!/usr/bin/env python3
"""Fail when a Rust test is selected by no CI lane.

CI picks tests through hand-kept lists (`just test-unit`, the PostgreSQL lane,
the relay workflow steps), so a new test in an unlisted module silently runs
nowhere. This check asks nextest itself what each lane selects, so no filter
logic is re-implemented here:

1. Every workflow step that runs `cargo nextest` / `cargo test` / `just
   test-unit` / the PostgreSQL runner is executed in bash with a `cargo` shim
   first on PATH. The shim turns each test command into `cargo nextest list`
   with the same selection flags and records what matched. Bash therefore
   resolves quoting, multi-line `-E` filtersets, loops and recipe conditionals,
   exactly as in CI. `cargo nextest archive` is recorded so a later
   `--archive-file` run lists with the archive's build arguments.
2. The union of what the lanes select is compared with every test in the
   workspace (`--run-ignored all`).
3. Tests selected by no lane must be listed in the baseline. The baseline may
   only shrink: an unselected test that is not in it fails, and so does a
   baseline entry that is now selected or no longer exists.

Doctests and the desktop crate (desktop/src-tauri, a separate workspace) are
out of scope.

Usage:
  scripts/check-test-selection.py                  # check
  scripts/check-test-selection.py --write-baseline # (re)generate the baseline
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
WORKFLOWS = REPO / ".github" / "workflows"
BASELINE = REPO / "scripts" / "test-selection-baseline.txt"

# A step is a test lane when its script runs one of these.
LANE_STEP = re.compile(
    r"\bcargo\s+(?:nextest|test)\b|\bjust\s+test-unit\b|postgres-test-run\.sh"
)

# Flags are classified explicitly so a new CI flag fails loudly here instead of
# silently changing what a lane is thought to select.
PASS_VALUE = {"-p", "--package", "--exclude", "--test", "--bin", "--example",
              "--bench", "--features", "-F", "-E", "--filterset"}
PASS_BOOL = {"--workspace", "--all", "--lib", "--bins", "--tests", "--examples",
             "--benches", "--all-targets", "--all-features",
             "--no-default-features", "--ignore-default-filter", "--locked",
             "--frozen", "--offline"}
# Build/run tuning that does not change which tests are selected.
DROP_VALUE = {"--cargo-profile", "--target", "--target-dir", "--test-threads",
              "-j", "--build-jobs", "--retries", "--max-fail", "--no-tests",
              "--status-level", "--final-status-level", "--failure-output",
              "--success-output", "--color", "--user-config-file"}
DROP_BOOL = {"--no-fail-fast", "--fail-fast", "--no-capture", "--nocapture",
             "--release", "-r", "--verbose", "-v", "--quiet", "-q"}
NEXTEST_PROFILE = {"-P", "--profile"}  # for `cargo test`, --profile is Cargo's
FEATURE_FLAGS = {"--features", "-F", "--all-features", "--no-default-features"}


class Skip(Exception):
    """A command outside this check's scope (doctests, the desktop crate)."""


class Unsupported(Exception):
    pass


def translate(argv: list[str]) -> tuple[str, list[str], list[str]]:
    """Map a cargo test command to `nextest list` arguments.

    Returns (kind, list_args, build_args): `kind` is "run" or "archive";
    build_args are the target/feature arguments an archive was built with.
    """
    if argv[:1] == ["nextest"] and len(argv) > 1 and argv[1] in ("run", "archive"):
        kind, rest, is_nextest = ("archive" if argv[1] == "archive" else "run"), argv[2:], True
    elif argv[:1] == ["test"]:
        kind, rest, is_nextest = "run", argv[1:], False
    else:
        raise Unsupported(f"not a test command: cargo {' '.join(argv)}")

    out: list[str] = []
    filters: list[str] = []
    after: list[str] = []
    run_ignored = None
    archive_file = None
    i = 0
    in_libtest = False
    while i < len(rest):
        tok = rest[i]
        i += 1
        name, eq, inline = tok.partition("=") if tok.startswith("-") else (tok, "", "")

        def value() -> str:
            nonlocal i
            if eq:
                return inline
            if i >= len(rest):
                raise Unsupported(f"{name} needs a value in: {argv}")
            i += 1
            return rest[i - 1]

        if in_libtest:  # arguments after `--`, as libtest or nextest reads them
            if name == "--ignored":
                run_ignored = "only"
            elif name == "--include-ignored":
                run_ignored = "all"
            elif name == "--exact":
                after.append("--exact")
            elif name == "--skip":
                after += ["--skip", value()]
            elif name in ("--nocapture", "--no-capture", "--show-output"):
                pass
            elif name == "--test-threads":
                value()
            elif tok.startswith("-"):
                raise Unsupported(f"unclassified test-binary flag {tok} in: {argv}")
            else:
                filters.append(tok)
        elif tok == "--":
            in_libtest = True
        elif not tok.startswith("-"):
            filters.append(tok)
        elif name == "--doc":
            raise Skip("doctest")
        elif name == "--manifest-path":
            path = value()
            if "desktop/src-tauri" in path:
                raise Skip("desktop crate")
            out += ["--manifest-path", path]
        elif name == "--archive-file" and is_nextest:
            archive_file = value()
        elif name in NEXTEST_PROFILE and is_nextest:
            out += ["-P", value()]
        elif name == "--run-ignored" and is_nextest:
            run_ignored = {"ignored-only": "only", "only": "only", "all": "all",
                           "default": "default"}[value()]
        elif name in PASS_VALUE:
            out += [name, value()]
        elif name in PASS_BOOL:
            out.append(name)
        elif name in DROP_VALUE:
            value()
        elif name in DROP_BOOL:
            pass
        else:
            raise Unsupported(f"unclassified flag {tok} in: cargo {' '.join(argv)}; "
                              "classify it in scripts/check-test-selection.py")

    build_args = [a for a in out]
    list_args = list(out)
    if run_ignored:
        list_args += ["--run-ignored", run_ignored]
    list_args += filters
    if after:
        list_args += ["--", *after]
    if kind == "archive":
        return "archive", [archive_file or ""], build_args
    if archive_file:
        list_args = ["@archive", archive_file] + list_args
    return kind, list_args, build_args


def run_list(real_cargo: str, args: list[str]) -> dict:
    cmd = [real_cargo, "nextest", "list", "--message-format", "json",
           "--color", "never", "--cargo-quiet", *args]
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, cwd=REPO)
    if proc.returncode != 0:
        raise RuntimeError(f"command failed: {' '.join(cmd)}\n{proc.stderr}")
    return json.loads(proc.stdout)


def compact(listing: dict) -> dict:
    matched: dict[str, list[str]] = {}
    seen: dict[str, dict] = {}
    for bid, suite in listing.get("rust-suites", {}).items():
        for test, info in suite["testcases"].items():
            if info["filter-match"]["status"] == "matches":
                matched.setdefault(bid, []).append(test)
            seen.setdefault(bid, {})[test] = [bool(info["ignored"]),
                                              suite["package-name"]]
    return {"matched": matched, "seen": seen}


def shim_main(argv: list[str]) -> int:
    """Stand in for `cargo`: list test commands, forward everything else."""
    real = os.environ["CHECK_REAL_CARGO"]
    state = Path(os.environ["CHECK_STATE"])
    lane = os.environ["CHECK_LANE"]
    if argv[:1] not in (["test"], ["nextest"]) or argv[:2] == ["nextest", "list"]:
        os.execv(real, [real, *argv])
    try:
        kind, list_args, build_args = translate(argv)
    except Skip as why:
        sys.stderr.write(f"[selection] skipped ({why}): cargo {' '.join(argv)}\n")
        return 0
    except Unsupported as why:
        sys.stderr.write(f"[selection] {why}\n")
        return 1
    archives = state / "archives.json"
    known = json.loads(archives.read_text()) if archives.exists() else {}
    if kind == "archive":
        known[list_args[0]] = build_args
        archives.write_text(json.dumps(known))
        return 0
    if list_args[:1] == ["@archive"]:
        archive = list_args[1]
        if archive not in known:
            sys.stderr.write(f"[selection] archive {archive} was never built by a "
                             "`cargo nextest archive` step\n")
            return 1
        list_args = known[archive] + list_args[2:]
    # Bash only needs the exit status, so listing is deferred and run in
    # parallel by the main process.
    lane_dir = state / "queue" / lane
    lane_dir.mkdir(parents=True, exist_ok=True)
    record = {"lane": lane, "argv": argv, "list_args": list_args,
              "windows": os.environ.get("CHECK_WINDOWS") == "1"}
    (lane_dir / f"{len(list(lane_dir.iterdir())):03d}.json").write_text(json.dumps(record))
    return 0


# --- workflow step extraction (no YAML parser in the standard library) -------

EXPR = re.compile(r"\$\{\{.*?\}\}")


def workflow_steps(path: Path) -> list[dict]:
    lines = path.read_text().splitlines()
    steps = []
    job = ""
    for idx, line in enumerate(lines):
        m = re.match(r"^  ([\w-]+):\s*$", line)
        if m and idx and any(l.startswith("jobs:") for l in lines[:idx]):
            job = m.group(1)
        m = re.match(r"^(\s*)(- )?run:\s*(.*)$", line)
        if not m:
            continue
        key_indent = len(m.group(1)) + (2 if m.group(2) else 0)
        value = m.group(3).strip()
        if value[:1] in ("|", ">"):
            folded = value[0] == ">"
            body: list[str] = []
            j = idx + 1
            while j < len(lines) and (not lines[j].strip() or
                                      len(lines[j]) - len(lines[j].lstrip()) > key_indent):
                body.append(lines[j])
                j += 1
            width = min((len(l) - len(l.lstrip()) for l in body if l.strip()), default=0)
            script = (" ".join(l.strip() for l in body) if folded
                      else "\n".join(l[width:] for l in body))
        else:
            script = value.strip("'\"")
        # The step spans from its `- ` line to the next one at the same depth.
        start = idx
        while start > 0 and not re.match(rf"^ {{{key_indent - 2}}}- ", lines[start]):
            start -= 1
        end = idx + 1
        while end < len(lines) and (not lines[end].strip() or
                                    len(lines[end]) - len(lines[end].lstrip()) >= key_indent):
            end += 1
        block = lines[start:end]
        step = {"file": path.name, "job": job, "name": "", "script": script, "env": {},
                "line": idx + 1}
        in_env = False
        for raw in block:
            body_line = re.sub(r"^(\s*)- ", r"\1  ", raw)
            ind = len(body_line) - len(body_line.lstrip())
            text = body_line.strip()
            if ind == key_indent:
                in_env = text == "env:"
                if text.startswith("name:"):
                    step["name"] = text[5:].strip().strip("'\"")
                if text.startswith("working-directory:"):
                    step["workdir"] = text.split(":", 1)[1].strip()
            elif in_env and ind > key_indent and ":" in text and not text.startswith("#"):
                k, v = text.split(":", 1)
                step["env"][k.strip()] = EXPR.sub("x", v.strip().strip("'\""))
        steps.append(step)
    return steps


def lane_steps() -> list[dict]:
    found = []
    for path in sorted(WORKFLOWS.glob("*.yml")):
        for step in workflow_steps(path):
            if not LANE_STEP.search(step["script"]):
                continue
            if "workdir" in step:
                raise SystemExit(f"{path.name}:{step['line']}: test step with "
                                 "working-directory is unsupported")
            if EXPR.search(step["script"]):
                raise SystemExit(f"{path.name}:{step['line']}: test step uses a "
                                 "${{ }} expression; the check cannot resolve it")
            step["windows"] = "$env:" in step["script"]
            if step["windows"]:  # PowerShell step; the host cannot cross-build.
                step["script"] = re.sub(r"--target\s+\$env:\w+", "", step["script"])
            found.append(step)
    return found


def lane_label(step: dict) -> str:
    return f"{step['file']}:{step['job']}:{step['name'] or step['line']}"


def run_lane(step: dict, state: Path, shim_dir: Path, real_cargo: str) -> str | None:
    slug = re.sub(r"[^\w.-]+", "_", lane_label(step))
    script = state / f"{slug}.sh"
    script.write_text(step["script"] + "\n")
    env = dict(os.environ)
    env.update(step["env"])
    env.update({
        "PATH": f"{shim_dir}{os.pathsep}{os.environ['PATH']}",
        "CHECK_REAL_CARGO": real_cargo,
        "CHECK_STATE": str(state),
        "CHECK_LANE": slug,
        "CHECK_WINDOWS": "1" if step["windows"] else "0",
        # The PostgreSQL runner resolves dropdb before it runs cargo.
        "PG_BIN_DIR": str(shim_dir),
    })
    proc = subprocess.run(["bash", "-e", str(script)], cwd=REPO, env=env,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if proc.returncode != 0:
        return f"{lane_label(step)} failed (exit {proc.returncode}):\n{proc.stdout}"
    return None


# --- comparison --------------------------------------------------------------


def read_baseline() -> dict[str, set[str]]:
    result: dict[str, set[str]] = {}
    current = None
    for line in BASELINE.read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        if line.startswith("[") and line.endswith("]"):
            current = line[1:-1]
            result[current] = set()
        elif current is None:
            raise SystemExit(f"{BASELINE}: test before any [binary] header")
        else:
            result[current].add(line)
    return result


HEADER = """\
# Rust tests that no CI lane selects today (see scripts/check-test-selection.py).
# This list may only shrink. To remove a test from it, select it in a lane
# (`just test-unit`, the PostgreSQL lane, or a step in .github/workflows/
# _ci-relay.yml) and delete its line. Never add a line to hide a new test:
# select the test instead. Sections are nextest binary ids.
"""


def write_baseline(unselected: dict[str, dict[str, list]]) -> None:
    out = [HEADER]
    for bid in sorted(unselected):
        out.append(f"\n[{bid}]\n")
        out.extend(f"{name}\n" for name in sorted(unselected[bid]))
    BASELINE.write_text("".join(out))


def hint(bid: str, ignored: bool, package: str) -> str:
    if ignored:
        return (f"it is #[ignore]d: put it in a `postgres_tests` module (or a "
                f"`postgres_*` test binary) so the PostgreSQL lane runs it, or "
                f"add a step for {package} in .github/workflows/_ci-relay.yml")
    return (f"add `cargo nextest run -p {package} ...` for binary `{bid}` to "
            "`just test-unit` in the Justfile")


def main() -> int:
    if len(sys.argv) > 1 and sys.argv[1] == "--cargo-shim":
        return shim_main(sys.argv[2:])

    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--write-baseline", action="store_true",
                        help="regenerate the baseline from the current selection")
    parser.add_argument("--allow-growth", action="store_true",
                        help="with --write-baseline, permit adding tests")
    parser.add_argument("--jobs", type=int, default=4,
                        help="nextest list commands to run concurrently")
    parser.add_argument("--state-dir", help="keep per-lane results here")
    args = parser.parse_args()

    started = time.monotonic()
    real_cargo = shutil.which("cargo")
    if not real_cargo or not shutil.which("cargo-nextest"):
        raise SystemExit("cargo and cargo-nextest are required (run `. bin/activate-hermit`)")

    tmp = tempfile.TemporaryDirectory(prefix="test-selection-")
    state = Path(args.state_dir) if args.state_dir else Path(tmp.name)
    shutil.rmtree(state / "queue", ignore_errors=True)
    (state / "archives.json").unlink(missing_ok=True)
    state.mkdir(parents=True, exist_ok=True)
    shim_dir = Path(tmp.name) / "shim"
    shim_dir.mkdir()
    (shim_dir / "cargo").write_text(
        f'#!/bin/sh\nexec python3 -I "{Path(__file__).resolve()}" --cargo-shim "$@"\n')
    (shim_dir / "dropdb").write_text("#!/bin/sh\nexit 0\n")
    for name in ("cargo", "dropdb"):
        (shim_dir / name).chmod(0o755)

    steps = lane_steps()
    if not steps:
        raise SystemExit("no test steps found in .github/workflows")
    # Archives must exist before the steps that run them.
    builders = [s for s in steps if "nextest archive" in s["script"]]
    runners = [s for s in steps if s not in builders]
    errors = []
    for step in builders + runners:  # the shim only queues, so this is quick
        err = run_lane(step, state, shim_dir, real_cargo)
        if err:
            errors.append(err)
    if errors:
        print("\n\n".join(errors), file=sys.stderr)
        return 1

    queued = [json.loads(p.read_text()) for p in sorted((state / "queue").glob("*/*.json"))]
    if not queued:
        raise SystemExit("no test command was found in the workflow steps")
    # Universe: everything in the workspace; lanes with a feature set add the
    # tests it enables (e.g. `--features launchdarkly`).
    universe_args = ["--workspace", "--run-ignored", "all"]
    jobs = {tuple(r["list_args"]) for r in queued} | {tuple(universe_args)}

    def list_one(list_args: tuple) -> tuple[tuple, dict | str]:
        try:
            return list_args, compact(run_list(real_cargo, list(list_args)))
        except RuntimeError as why:
            return list_args, str(why)

    # Identical commands (e.g. repeated archive runs) are listed once.
    listed: dict[tuple, dict] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        for list_args, result in pool.map(list_one, sorted(jobs)):
            if isinstance(result, str):
                errors.append(result)
            else:
                listed[list_args] = result
    if errors:
        print("\n\n".join(errors), file=sys.stderr)
        return 1

    universe: dict[tuple[str, str], tuple[bool, str]] = {}
    for bid, tests in listed[tuple(universe_args)]["seen"].items():
        for name, (ignored, package) in tests.items():
            universe[(bid, name)] = (ignored, package)

    selected: set[tuple[str, str]] = set()
    problems = []
    commands = len(queued)
    for record in queued:
        result = listed[tuple(record["list_args"])]
        count = 0
        for bid, names in result["matched"].items():
            for name in names:
                selected.add((bid, name))
                count += 1
        if any(a in FEATURE_FLAGS for a in record["list_args"]):
            for bid, tests in result["seen"].items():
                for name, (ignored, package) in tests.items():
                    universe.setdefault((bid, name), (ignored, package))
        # Windows-only steps list tests that the host cannot see.
        if count == 0 and not record["windows"]:
            problems.append(f"{record['lane']}: `cargo {' '.join(record['argv'])}` "
                            "selects no tests (renamed package or broken filter?)")

    unselected: dict[str, dict[str, list]] = {}
    for (bid, name), (ignored, package) in universe.items():
        if (bid, name) not in selected:
            unselected.setdefault(bid, {})[name] = [ignored, package]

    if args.write_baseline:
        if BASELINE.exists() and not args.allow_growth:
            old = read_baseline()
            grown = sum(1 for bid, t in unselected.items() for n in t
                        if n not in old.get(bid, ()))
            if grown:
                print(f"refusing to add {grown} tests to the baseline; select them in a "
                      "lane instead (or pass --allow-growth)", file=sys.stderr)
                return 1
        write_baseline(unselected)
        total = sum(len(t) for t in unselected.values())
        print(f"wrote {BASELINE.relative_to(REPO)}: {total} tests in {len(unselected)} binaries")
        return 0

    baseline = read_baseline()
    new = {(b, n): unselected[b][n] for b in unselected for n in unselected[b]
           if n not in baseline.get(b, ())}
    selected_now = [(b, n) for b, names in baseline.items() for n in sorted(names)
                    if (b, n) in selected]
    gone = [(b, n) for b, names in baseline.items() for n in sorted(names)
            if (b, n) not in universe]

    if new:
        problems.append(f"{len(new)} test(s) run in no CI lane:")
        shown = 0
        for (bid, name), (ignored, package) in sorted(new.items()):
            if shown < 25:
                problems.append(f"  {bid}  {name}\n    {hint(bid, ignored, package)}")
            shown += 1
        if shown > 25:
            problems.append(f"  ... and {shown - 25} more")
    if selected_now:
        problems.append(f"{len(selected_now)} baseline entr(ies) are now selected by a lane; "
                        "delete them from scripts/test-selection-baseline.txt:")
        problems += [f"  {b}  {n}" for b, n in selected_now[:25]]
    if gone:
        problems.append(f"{len(gone)} baseline entr(ies) name tests that no longer exist; "
                        "delete them from scripts/test-selection-baseline.txt:")
        problems += [f"  {b}  {n}" for b, n in gone[:25]]

    elapsed = time.monotonic() - started
    summary = (f"{commands} test commands from {len(steps)} workflow steps select "
               f"{len(selected)} of {len(universe)} tests; "
               f"{sum(len(v) for v in baseline.values())} baselined ({elapsed:.0f}s)")
    if problems:
        print("Test selection check failed:\n" + "\n".join(problems) + f"\n\n{summary}",
              file=sys.stderr)
        return 1
    print(summary)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
