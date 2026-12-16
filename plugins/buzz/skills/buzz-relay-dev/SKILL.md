---
name: buzz-relay-dev
description: >
  Develop and validate this Buzz relay repository: Hermit toolchain, just
  recipes, local Docker services, migrations, and the CI gate. Use when
  setting up, building, testing, or contributing to block/buzz.
---

# Buzz relay development

This repository (`block/buzz`) holds the relay, NIP specs, shared Rust crates,
and the `buzz` CLI. Desktop and mobile clients live in other repos — do not
land client-only work here.

Read [AGENTS.md](https://github.com/block/buzz/blob/main/AGENTS.md) and [CONTRIBUTING.md](https://github.com/block/buzz/blob/main/CONTRIBUTING.md)
before non-trivial changes. For product direction, read [VISION.md](https://github.com/block/buzz/blob/main/VISION.md)
and the relevant `VISION_*.md` docs.

## Toolchain

Always activate Hermit so pinned tools win over anything else on `PATH`:

```bash
. ./bin/activate-hermit
```

Copy config once if needed: `cp .env.example .env`.

## Day-to-day commands

```bash
just setup          # bootstrap tools, Docker (Postgres/Redis/MinIO), migrations, JS deps
just relay          # run the relay at ws://localhost:3000 (starts services if needed)
just build          # Rust workspace build
just check          # lint, formatting, and repo policy checks
just test-unit      # unit tests (no infra)
just test           # full integration suite (needs Postgres + Redis)
just ci             # full local CI gate (check + unit tests + web build)
just fix-all        # auto-fix formatting (rustfmt + web formatters)
```

Relay liveness after `just relay`:

```bash
curl -s http://localhost:3000/_liveness
```

## Quality gates that matter

- Run `just ci` before any PR. Clippy passing does not mean `fmt` passes.
- Commit with `git commit -s` (DCO). Conventional Commits:
  `feat(scope): …`, `fix(scope): …`, `docs(scope): …`.
- No `unsafe`. Do not add new `unwrap()` / `expect()` on production paths.
- New public API needs doc comments.
- Open-source boundary: never commit Block-internal hosts, orgs, employees, or
  company-specific special cases. Use example values in tests and docs.

## Schema and migrations

Changes under `migrations/`, `schema/`, or schema-dependent `buzz-db` queries
must follow [docs/database.md](https://github.com/block/buzz/blob/main/docs/database.md): no new triggers,
functions, or foreign keys; no data backfills in migrations; update every
schema location; keep migrations compatible with the currently deployed relay;
never make a migration refuse a populated table.

## Agent-facing surfaces in this repo

| Surface | Location | Notes |
|---------|----------|-------|
| CLI | `crates/buzz-cli` | Prefer new agent operations as CLI subcommands |
| Dev MCP | `crates/buzz-dev-mcp` | Shell + file tools for agents |
| ACP harness | `crates/buzz-acp` | Bridges Buzz events to agents |
| Agent | `crates/buzz-agent` | Minimal ACP agent |
| Event kinds | `crates/buzz-core/src/kind.rs` | Define new kinds here first |
| Workflows | `crates/buzz-workflow` | YAML-as-code; evalexpr conditions |

Prefer modeling new features as Nostr event kinds handled by the relay over
new HTTP JSON APIs. HTTP stays reserved for Blossom media, webhooks, git
smart HTTP, NIP-11/05, health, and the generic `/events` `/query` `/count`
bridge.

## Tests to run for common touch sets

| You changed | Run |
|-------------|-----|
| Formatting / docs / plugin manifests only (local iteration) | Validate JSON and run any manifest checks; still run `just ci` before opening a PR (row below) |
| `buzz-cli` / MCP / agent crates | `cargo test -p <crate>` and relevant unit tests |
| `buzz-relay`, `buzz-db`, `buzz-auth` | `just test` (Postgres + Redis) |
| Anything destined for a PR | `just ci` |

E2E suites live under `crates/buzz-test-client/tests/` — see [TESTING.md](https://github.com/block/buzz/blob/main/TESTING.md).

## Gotchas

1. Worktrees: `cd` into the worktree in the same shell command; CWD does not
   persist across agent tool calls unless the tool says so.
2. Channel scoping uses `h` tags (NIP-29), not `e` tags, for in-channel events.
3. Kind `39000` is channel metadata — not kind `41`.
4. Relay queries must specify `kinds` or the p-gate returns 403.
