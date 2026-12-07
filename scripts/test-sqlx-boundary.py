#!/usr/bin/env python3
"""Exercise the SQLx boundary guard through its real command.

Each case builds a small Cargo workspace and runs the guard on it, so Cargo
itself resolves membership, workspace inheritance and renames.
"""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
GUARD = ROOT / "scripts/check-sqlx-boundary.py"
WORKSPACE = """
[workspace]
resolver = "2"
members = ["buzz-db", "buzz-push-gateway", "buzz-webhook-gateway", "app"]

[workspace.dependencies]
sqlx = { version = "0.9" }
db_driver = { package = "sqlx", version = "0.9" }
buzz-db = { path = "buzz-db" }
buzz-db-test = { package = "buzz-db", path = "buzz-db", features = ["test-support"] }
"""


def manifest(name: str, sections: str = "") -> str:
    return f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n{sections}\n'


def run_guard(root: Path) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, str(GUARD), str(root)],
        capture_output=True,
        text=True,
        check=False,
    )


class SqlxBoundaryTests(unittest.TestCase):
    def workspace(self, app: str, extra: dict | None = None) -> subprocess.CompletedProcess:
        """Run the guard on a workspace with buzz-db, both standalone gateways and
        an `app` crate whose dependency sections are `app`. `extra` maps more
        crate directories to their manifests."""
        crates = {
            "buzz-db": manifest(
                "buzz-db",
                "[dependencies]\nsqlx = { workspace = true }\n\n[features]\ntest-support = []",
            ),
            "buzz-push-gateway": manifest(
                "buzz-push-gateway", "[dependencies]\nsqlx = { workspace = true }"
            ),
            "buzz-webhook-gateway": manifest(
                "buzz-webhook-gateway", "[dependencies]\nsqlx = { workspace = true }"
            ),
            "app": manifest("app", app),
        }
        crates.update(extra or {})
        with tempfile.TemporaryDirectory(prefix="buzz-sqlx-boundary-") as directory:
            root = Path(directory)
            (root / "Cargo.toml").write_text(WORKSPACE)
            for crate, text in crates.items():
                (root / crate / "src").mkdir(parents=True)
                (root / crate / "src/lib.rs").write_text("")
                (root / crate / "Cargo.toml").write_text(text)
            return run_guard(root)

    def test_current_repository_passes(self):
        result = run_guard(ROOT)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_buzz_db_and_standalone_gateways_pass(self):
        result = self.workspace("")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_sqlx_outside_buzz_db_fails(self):
        cases = [
            ("normal dependency", "[dependencies]\nsqlx = { workspace = true }", "[dependencies] sqlx"),
            (
                "direct rename",
                '[dependencies]\ndb = { package = "sqlx", version = "0.9" }',
                "[dependencies] db",
            ),
            (
                "inherited rename",
                "[dependencies]\ndb_driver = { workspace = true }",
                "[dependencies] db_driver",
            ),
            ("driver crate", '[dependencies]\nsqlx-postgres = "0.9"', "[dependencies] sqlx-postgres"),
            (
                "build dependency",
                "[build-dependencies]\nsqlx = { workspace = true }",
                "[build-dependencies] sqlx",
            ),
            (
                "target dependency",
                "[target.'cfg(unix)'.dependencies]\nsqlx = { workspace = true }",
                "[target.cfg(unix).dependencies] sqlx",
            ),
        ]
        for name, sections, diagnostic in cases:
            with self.subTest(name=name):
                result = self.workspace(sections)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(f"app {diagnostic}", result.stderr)

    def test_implicit_member_is_checked(self):
        # `hidden` is not in `members`, but Cargo makes it a member because
        # `app` depends on it by a path inside the workspace.
        result = self.workspace(
            '[dependencies]\nhidden = { path = "../hidden" }',
            {"hidden": manifest("hidden", "[dependencies]\nsqlx = { workspace = true }")},
        )
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("hidden [dependencies] sqlx", result.stderr)

    def test_buzz_db_test_support_outside_dev_dependencies_fails(self):
        cases = [
            (
                "direct",
                '[dependencies]\nbuzz-db = { workspace = true, features = ["test-support"] }',
                "[dependencies] buzz-db (test-support feature)",
            ),
            (
                "inherited",
                "[dependencies]\nbuzz-db-test = { workspace = true }",
                "[dependencies] buzz-db-test (test-support feature)",
            ),
            (
                "build dependency",
                '[build-dependencies]\nbuzz-db = { workspace = true, features = ["test-support"] }',
                "[build-dependencies] buzz-db (test-support feature)",
            ),
            (
                "own feature",
                '[dependencies]\nbuzz-db = { workspace = true }\n\n'
                '[features]\ndefault = ["buzz-db/test-support"]',
                '[features] default = buzz-db/test-support',
            ),
            (
                "own weak feature on a renamed dependency",
                '[dependencies]\ndb = { package = "buzz-db", path = "../buzz-db", optional = true }\n\n'
                '[features]\nfixtures = ["db?/test-support"]',
                '[features] fixtures = db?/test-support',
            ),
        ]
        for name, sections, diagnostic in cases:
            with self.subTest(name=name):
                result = self.workspace(sections)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(f"app {diagnostic}", result.stderr)

    def test_dev_dependency_passes(self):
        for sections in [
            "[dev-dependencies]\nsqlx = { workspace = true }",
            '[dependencies]\nbuzz-db = { workspace = true }\n\n'
            '[dev-dependencies]\nbuzz-db = { workspace = true, features = ["test-support"] }',
        ]:
            with self.subTest(sections=sections):
                result = self.workspace(sections)
                self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
