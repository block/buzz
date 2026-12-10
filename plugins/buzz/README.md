# Buzz agent plugin

Shared agent skills for Buzz, installed through the generic `.agents` plugin
marketplace (Claude Code and Codex also consume this repo).

Skills:

| Skill | Purpose |
|-------|---------|
| `buzz-cli` | Agent-first `buzz` CLI against a relay |
| `buzz-dev-mcp` | Developer MCP server (`shell`, files, images, todos) |
| `buzz-relay-dev` | Hermit/`just` local relay development and CI |
| `buzz-workflows` | YAML workflow create / trigger / approve |

The plugin does not bundle the `buzz-dev-mcp` server, since the binary is built
from this repository. The `buzz-dev-mcp` skill explains how to build it
(`cargo build -p buzz-dev-mcp`) and register it in your MCP client.

## Install

**Generic marketplace** (preferred entry point):

```text
.agents/plugins/marketplace.json  →  plugins/buzz
```

**Claude Code:**

```sh
claude plugin marketplace add block/buzz
claude plugin install buzz@buzz
```

**Codex:**

```sh
codex plugin marketplace add block/buzz
codex plugin add buzz@buzz
```
