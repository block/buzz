# Buzz agent plugin

Shared agent skills for Buzz, installed through the generic `.agents` plugin
marketplace (Claude Code and Codex also consume this repo).

Skills:

| Skill | Purpose |
|-------|---------|
| `buzz-cli` | Agent-first `buzz` CLI against a relay |
| `buzz-relay-dev` | Hermit/`just` local relay development and CI |
| `buzz-workflows` | YAML workflow create / trigger / approve |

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
