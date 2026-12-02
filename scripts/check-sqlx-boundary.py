#!/usr/bin/env python3
"""Fail when a workspace crate other than buzz-db depends on SQLx (Python 3.11+).

Every crate reaches Postgres only through `buzz-db` (see ARCHITECTURE.md), so
only `buzz-db` may depend on SQLx in its normal or build dependencies.

Exemptions:
- `buzz-push-gateway` is a separate service with its own database and pool.
- `[dev-dependencies]` are allowed in every crate. Test fixtures seed and
  inspect rows with raw SQL, and the `buzz-db` `test-support` feature hands
  them a raw pool. Dev-dependencies never reach a production build.
"""

import sys
import tomllib
from pathlib import Path


ALLOWED = {"buzz-db", "buzz-push-gateway"}
SECTIONS = ("dependencies", "build-dependencies")


def is_sqlx(name: str, spec) -> bool:
    package = spec.get("package", name) if isinstance(spec, dict) else name
    return package == "sqlx" or package.startswith("sqlx-")


def violations(root: Path) -> list[str]:
    workspace = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]
    found = []
    for member in workspace["members"]:
        manifest = tomllib.loads((root / member / "Cargo.toml").read_text())
        crate = manifest["package"]["name"]
        if crate in ALLOWED:
            continue
        tables = [(section, manifest.get(section, {})) for section in SECTIONS]
        for target, config in manifest.get("target", {}).items():
            tables += [(f"target.{target}.{section}", config.get(section, {})) for section in SECTIONS]
        for section, dependencies in tables:
            for name, spec in dependencies.items():
                if is_sqlx(name, spec):
                    found.append(f"{crate} [{section}] {name}")
    return found


if __name__ == "__main__":
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parents[1]
    try:
        found = violations(root)
    except (OSError, KeyError, TypeError, tomllib.TOMLDecodeError) as error:
        sys.exit(f"SQLx boundary check could not read the workspace: {error}")
    if found:
        sys.exit(
            "SQLx boundary check failed: only buzz-db may depend on sqlx outside "
            "[dev-dependencies]. Add a buzz-db method instead.\n  " + "\n  ".join(found)
        )
    print("Only buzz-db (and the separate push gateway) depend on SQLx outside tests")
