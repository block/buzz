#!/usr/bin/env python3
"""Fail when a workspace crate outside buzz-db and the standalone gateways uses SQLx.

Every relay crate reaches Postgres only through `buzz-db` (see ARCHITECTURE.md), so
only `buzz-db` may depend on SQLx in its normal or build dependencies. For the
same reason, no crate may turn on the `buzz-db` `test-support` feature, which
exposes the raw pool, outside `[dev-dependencies]`.

Cargo resolves the workspace (`cargo metadata --no-deps`), so the check sees
what Cargo builds: implicit members (path dependencies inside the workspace),
dependencies inherited from `[workspace.dependencies]`, and renamed ones.

Exemptions:
- `buzz-push-gateway` and `buzz-webhook-gateway` own separate databases and pools.
- `[dev-dependencies]` are allowed in every crate. Test fixtures seed and
  inspect rows with raw SQL, and the `buzz-db` `test-support` feature hands
  them a raw pool. Dev-dependencies never reach a production build.
"""

import json
import subprocess
import sys
from pathlib import Path


ALLOWED = {"buzz-db", "buzz-push-gateway"}
SECTIONS = {None: "dependencies", "build": "build-dependencies"}


def is_sqlx(package: str) -> bool:
    return package == "sqlx" or package.startswith("sqlx-")


def workspace_packages(root: Path) -> list[dict]:
    output = subprocess.run(
        [
            "cargo",
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
            "--manifest-path",
            str(root / "Cargo.toml"),
        ],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    return json.loads(output)["packages"]


def violations(packages: list[dict]) -> list[str]:
    found = []
    for package in packages:
        if package["name"] in ALLOWED:
            continue
        for dependency in package["dependencies"]:
            # `name` is the package Cargo builds; `rename` is the key the
            # manifest uses for it.
            if dependency["kind"] not in SECTIONS:
                continue
            if is_sqlx(dependency["name"]):
                if package["name"] == "buzz-webhook-gateway":
                    continue
                problem = ""
            elif dependency["name"] == "buzz-db" and "test-support" in dependency["features"]:
                problem = " (test-support feature)"
            else:
                continue
            section = SECTIONS[dependency["kind"]]
            if dependency["target"]:
                section = f"target.{dependency['target']}.{section}"
            key = dependency["rename"] or dependency["name"]
            found.append(f"{package['name']} [{section}] {key}{problem}")
        # A crate's own `[features]` can also turn the feature on, as
        # `buzz-db/test-support` or `buzz-db?/test-support`. Cargo reports that
        # only in the package's features, not on the dependency.
        keys = {
            dependency["rename"] or dependency["name"]
            for dependency in package["dependencies"]
            if dependency["kind"] in SECTIONS and dependency["name"] == "buzz-db"
        }
        for feature, enables in sorted(package["features"].items()):
            for entry in enables:
                key, _, enabled = entry.partition("/")
                if enabled == "test-support" and key.removesuffix("?") in keys:
                    found.append(f"{package['name']} [features] {feature} = {entry}")
    return found


if __name__ == "__main__":
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parents[1]
    try:
        found = violations(workspace_packages(root))
    except subprocess.CalledProcessError as error:
        sys.exit(f"SQLx boundary check could not read the workspace:\n{error.stderr}")
    if found:
        sys.exit(
            "SQLx boundary check failed: only buzz-db and the standalone push and webhook gateways may "
            "depend on sqlx, and no crate may turn on buzz-db's test-support feature, "
            "outside [dev-dependencies]. "
            "Add a buzz-db method instead.\n  " + "\n  ".join(found)
        )
    print(
        "Only buzz-db and the standalone push and webhook gateways depend on SQLx, and no crate "
        "turns on buzz-db test-support, outside tests"
    )
