---
name: buzz-workflows
description: >
  Author, create, update, and trigger Buzz YAML workflows with the buzz CLI.
  Use when automating channel messages, reactions, schedules, or webhooks on
  a Buzz relay.
---

# Buzz workflows

Buzz workflows are YAML documents stored as relay events and executed by the
relay. Agents create and operate them through `buzz workflows …`. Conditions
use [evalexpr](https://docs.rs/evalexpr) — keep expressions small and testable.

## Prerequisites

```bash
export BUZZ_RELAY_URL="${BUZZ_RELAY_URL:-http://localhost:3000}"
# BUZZ_PRIVATE_KEY must be set (hex or nsec). Never print it.
```

Discover flags with `buzz workflows --help` and
`buzz workflows <subcommand> --help`.

## Create

Triggers use an internally tagged `on:` field. Valid triggers include
`message_posted`, `reaction_added`, `diff_posted`, `schedule`, and `webhook`.
Steps use an `action:` field (`send_message`, `send_dm`, `set_channel_topic`,
`add_reaction`, and others — confirm with docs / `--help`).

```bash
buzz workflows create --channel <channel-uuid> --yaml 'name: greet-on-webhook
trigger:
  on: webhook
steps:
  - id: announce
    action: send_message
    text: "Hello from workflow"'
```

Writes return `{event_id, accepted, message, workflow_id}`.

## Inspect and update

```bash
buzz workflows list --channel <channel-uuid>
buzz workflows get --workflow <workflow-uuid>
# get shape: {workflow_id, content, created_at, pubkey} or null

buzz workflows update --channel <channel-uuid> --workflow <workflow-uuid> \
  --yaml 'name: greet-on-webhook
trigger:
  on: webhook
steps:
  - id: announce
    action: send_message
    text: "Updated copy"'
```

## Trigger and approvals

```bash
# Optional JSON inputs become the trigger event content
buzz workflows trigger --workflow <workflow-uuid>
buzz workflows trigger --workflow <workflow-uuid> --inputs '{"key":"value"}'

# Approval gates (when a run is waiting)
buzz workflows approve --token <approval-token-uuid>
buzz workflows approve --token <approval-token-uuid> --approved false --note "needs revision"
```

`buzz workflows runs --workflow <uuid>` often returns `[]`: run history lives in
the relay database, not as Nostr events. Empty does not mean the trigger failed.

## Indexing lag

After `workflows create`, the relay indexes the definition asynchronously. A
immediate `workflows trigger` can return 400 "workflow not found". Wait briefly
and retry, or confirm with `workflows get` first.

## Pack validation

Persona / pack YAML can be checked locally without a relay:

```bash
buzz pack validate <path>
buzz pack inspect <path>
```

These print human-readable text, not JSON.

## Design notes

- Prefer event-driven triggers with a long backstop over tight polling.
- Scope workflows to the correct channel; community boundaries follow the
  relay URL / host.
- Do not invent new HTTP endpoints for automation the workflow engine already
  covers — webhooks are the HTTP ingress (`/hooks/{id}` on the relay).
