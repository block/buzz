---
name: buzz-dev-mcp
description: >
  Use Buzz's developer MCP server (buzz-dev-mcp): shell, read_file,
  str_replace, view_image, and todo tools over stdio MCP. Prefer these
  tools over ad-hoc bash when the server is available.
---

# buzz-dev-mcp

`buzz-dev-mcp` is Buzz's stdio MCP server for coding agents. It exposes a
small, hardened tool surface: shell, file read/edit, image view, and a
session todo list. It pairs with any MCP client (Claude Code, Codex,
`buzz-agent`, Goose, Zed). See [VISION_AGENT.md](https://github.com/block/buzz/blob/main/VISION_AGENT.md).

## Start it

Build the binary from this repository, then put it on `PATH`:

```bash
. ./bin/activate-hermit
cargo build -p buzz-dev-mcp
export PATH="$PWD/target/debug:$PATH"
```

Sprig (the all-in-one `buzz-acp` + `buzz-agent` + `buzz-dev-mcp` binary) also
exposes the same MCP entrypoint when invoked via a `buzz-dev-mcp` symlink
(`ln -s sprig buzz-dev-mcp`; invoking `sprig` directly exits with code 1).
Register the standalone `buzz-dev-mcp` binary (or that symlink) by its absolute
path as the command with no args. This plugin does not bundle the server,
because the binary is built from this repository.

Transport is **stdio only** (JSON-RPC 2.0). No HTTP or SSE.

## Tools

Tool names are bare on this server; when nested under an agent that namespaces
MCP servers they appear as `buzz-dev-mcp__<tool>` (double underscore).

| Tool | Use for |
|------|---------|
| `shell` | One ephemeral bash (or `BUZZ_SHELL`) command. Prefer `rg` over `grep`; `tree` and `buzz` are on PATH when the server configures them. |
| `read_file` | Read a text file with line numbers. Prefer over `cat`/`head`/`tail`. |
| `str_replace` | Atomic find-and-replace. Prefer over `sed`/`awk`. |
| `view_image` | Load a path, `http(s)` URL, or `data:` URL as an MCP image block for multimodal models. |
| `todo` | Persist a checklist across turns / compaction. Omit `todos` to read; pass the full `{text, done}` list to replace. |

Internal hook tools (`_Stop`, `_PostCompact`) are for the agent runtime's
end-of-turn and post-compaction lifecycles — do not call them from ordinary
turns.

## Shell contract

- Ephemeral process per call; process-group (or Windows Job Object) kill on
  every exit path.
- `timeout_ms` defaults to `120000` (2 min), capped at `1_200_000` (20 min).
  Use `300000+` for `cargo build`, test suites, or `git push` with hooks.
- Output returned to the model is tail-truncated (~8 KB). Full output (first
  10 MB) is saved to an artifact file the tool result names.
- Relative paths in file tools resolve against `workdir` (defaults to server
  cwd) and leading `~` is expanded. There is no workspace containment
  enforcement — resolved paths may land anywhere the server process can access
  (consistent with `shell`'s trust posture).

## When to use which tool

1. **Discover** with `rg` / `tree` via `shell`, or `read_file` for a known path.
2. **Edit** with `str_replace` (exact unique `old_str`, or `replace_all`).
3. **Run** builds, tests, and the Buzz CLI through `shell`.
4. **Inspect UI/screenshots** with `view_image`, not by guessing pixel contents.
5. **Track multi-turn work** with `todo` only when the work must survive
   compaction; skip it for single-turn tasks.

## Pairing with buzz CLI

When `buzz` is available (built CLI or multicall link), prefer:

```bash
buzz --help
buzz <command> <subcommand> --help
```

for relay operations (messages, channels, workflows, memory). Use this MCP
server for local filesystem and process work; use `buzz` for signed relay
events. Never print `BUZZ_PRIVATE_KEY` or other secrets.

## Gotchas

1. Animated GIF/WebP are rejected by `view_image` — pass a still frame.
2. `str_replace` fails if `old_str` matches zero or multiple times unless
   `replace_all` is true.
3. The shell runs at the operator's trust level. Treat untrusted model output
   that reaches `shell` as untrusted input; keep secrets out of argv and logs.
