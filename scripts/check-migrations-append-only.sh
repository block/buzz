#!/usr/bin/env bash
# Fails when a migration that is already on main is edited, renamed or deleted.
#
# sqlx stores each applied migration's checksum. An edited migration makes
# every database that already ran it refuse to start (VersionMismatch), and a
# deleted or renamed one leaves those databases out of step with new ones.
# Fix forward with a new migration instead.
#
# The base is the merge base with origin/main, or the PR base (HEAD^1 of the
# merge commit) in GitHub Actions. CHECK_MIGRATIONS_BASE overrides it.
#
# Escape hatch for a deliberate rewrite, such as a consolidation every
# deployment has agreed to: BUZZ_ALLOW_MIGRATION_EDITS=1 locally, or the
# `migration-edit` label on the PR in CI.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

if [[ "${BUZZ_ALLOW_MIGRATION_EDITS:-}" == "1" ]]; then
  echo "Migration edits allowed by BUZZ_ALLOW_MIGRATION_EDITS=1."
  exit 0
fi

base="${CHECK_MIGRATIONS_BASE:-}"
if [[ -z "$base" ]]; then
  if [[ "${GITHUB_ACTIONS:-}" == "true" ]]; then
    base="HEAD^1"
  elif ! base="$(git merge-base origin/main HEAD)"; then
    echo "Could not find the merge base with origin/main. Fetch origin/main or set CHECK_MIGRATIONS_BASE." >&2
    exit 2
  fi
fi

changed="$(git diff --no-renames --name-status "$base" HEAD -- \
  'migrations/*.sql' 'crates/buzz-push-gateway/migrations/*.sql' | grep -v '^A' || true)"

if [[ -n "$changed" ]]; then
  echo "These migrations are already on main and must not change:" >&2
  echo "$changed" >&2
  echo "Revert them and add a new migration that fixes forward. See docs/database.md." >&2
  exit 1
fi
