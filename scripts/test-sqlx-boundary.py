#!/usr/bin/env python3
"""Exercise the SQLx boundary guard through its real command and manifests."""

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[1]
MEMBERS = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["members"]
RELAY = "crates/buzz-relay/Cargo.toml"


def append(text: str, addition: str) -> str:
    return text.rstrip("\n") + "\n\n" + addition + "\n"


class SqlxBoundaryTests(unittest.TestCase):
    def run_guard(self, manifest=None, change=None):
        with tempfile.TemporaryDirectory(prefix="buzz-sqlx-boundary-") as directory:
            root = Path(directory)
            shutil.copy(ROOT / "Cargo.toml", root / "Cargo.toml")
            for member in MEMBERS:
                path = Path(member) / "Cargo.toml"
                text = (ROOT / path).read_text()
                (root / member).mkdir(parents=True)
                (root / path).write_text(change(text) if str(path) == manifest else text)
            return subprocess.run(
                [sys.executable, str(ROOT / "scripts/check-sqlx-boundary.py"), str(root)],
                capture_output=True,
                text=True,
                check=False,
            )

    def test_current_repository_passes(self):
        result = self.run_guard()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_sqlx_outside_buzz_db_fails(self):
        cases = [
            ("normal dependency", "[dependencies.sqlx]\nworkspace = true", "[dependencies] sqlx"),
            ("renamed dependency", '[dependencies.db]\npackage = "sqlx"\nversion = "0.9"', "db"),
            ("driver crate", '[dependencies.sqlx-postgres]\nversion = "0.9"', "sqlx-postgres"),
            ("build dependency", "[build-dependencies]\nsqlx = { workspace = true }", "build-dependencies"),
            (
                "target dependency",
                "[target.'cfg(unix)'.dependencies]\nsqlx = { workspace = true }",
                "target.cfg(unix).dependencies",
            ),
        ]
        for name, addition, diagnostic in cases:
            with self.subTest(name=name):
                result = self.run_guard(RELAY, lambda text: append(text, addition))
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("buzz-relay", result.stderr)
                self.assertIn(diagnostic, result.stderr)

    def test_exemptions_pass(self):
        cases = [
            # The relay already has sqlx in [dev-dependencies]; another test
            # crate gaining one stays allowed.
            ("dev dependency", "crates/buzz-media/Cargo.toml", "[dev-dependencies.sqlx]\nworkspace = true"),
            ("push gateway", "crates/buzz-push-gateway/Cargo.toml", '[build-dependencies]\nsqlx-core = "0.9"'),
        ]
        for name, manifest, addition in cases:
            with self.subTest(name=name):
                result = self.run_guard(manifest, lambda text: append(text, addition))
                self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
