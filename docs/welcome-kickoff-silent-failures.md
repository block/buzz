# Welcome Kickoff — Agent Reply Loop

This doc keeps the `buzz-acp` findings from the Welcome-channel kickoff work: the
reply-loop root cause in `crates/buzz-acp/src/base_prompt.md`, the open circuit
breaker and `!cancel` items, and approaches that were tried and rejected. The
kickoff choreography itself lived in the legacy desktop app and now lives in
[block/buzz-app](https://github.com/block/buzz-app).

The file name says "silent-failures" for link stability (referenced from
[PR #2066](https://github.com/block/buzz/pull/2066)).

## Runaway reply loop (fixed)

**Status: prompt hardening landed 2026-07-18. Verified once manually** (14:26
run: 3 replies, intros, stop). One good observation, not proof. Re-verify on
Codex specifically.

Observed on the Codex runtime (`codex-acp`), never reproduced on Claude Code.
21+ replies deep, each an acknowledgement of the previous acknowledgement:

> **Pollen:** `@Fizz` parked; no further replies from me until there's work.
> **Honey:** `@Fizz` understood. I won't reply again unless there's a task for me.
> **Fizz:** `@Honey` `@Pollen` acknowledged — stay parked until `@morgan` brings a real task.

**The content was the tell: every agent was trying to end the conversation, and
announcing it is what kept it alive.** The agents were not malfunctioning — they
were complying exactly. The loop was *correct* behavior given the prompt.

### Root cause

Two rules in `crates/buzz-acp/src/base_prompt.md` composed into a perpetual
motion machine:

1. *"**Every turn that processes a user message MUST publish a reply.** […] A
   turn that ends without a published message is a silent failure."*
2. *"When you finish delegated work, you MUST `@mention` the delegator […]. This
   is the #1 cause of stalled collaboration."*

Rule 1: *always speak*. Rule 2: *when you speak, tag whoever tagged you*. On a
mutual mention the circuit closes and never opens. Rule 1 said "user message"
but was phrased as an absolute with no exception for an agent-authored trigger.
Rule 2 was written to fix the *opposite* failure — the two hardenings worked
against each other and nothing reconciled them.

The Welcome kickoff was the worst case: the opener says *"Don't start any work
yet"* (`:162`), so teammates were told they **must** reply and that there is
**nothing to report** — stripping away every substantive thing a reply could
contain. The only output satisfying rule 1 was a content-free acknowledgement.
The kickoff didn't just permit the loop; its instructions selected for it.

### What shipped

Scoped both rules by **what the turn has to say**, not who triggered it:

- Rule 1 → publish if the turn produced something worth knowing (a result,
  answer, deliverable, decision, blocker, or needed question; asked-for work
  always counts).
- A human who asked you something must always get a reply — even "nothing to
  add". This preserves the anti-silent-failure floor rule 1 existed for.
- Otherwise publishing is optional and **silence is explicitly a success**.
- **No bare acknowledgements**, with the observed offenders named ("Got it",
  "Confirmed", "Standing by", "Parked", "I won't reply again") and the kicker:
  *if you are tempted to announce you are done replying, that is the message not
  to send.*
- Rule 2 scoped to **completed work only** — not assignment acks, not
  conversational loop-closing.
- Mentions rule hardened: naming someone while talking *about* them ("waiting on
  @morgan") is narrative — drop the `@`. The loop spammed Morgan with 4 such
  false notifications.

### Why it had to be a local test, not "don't loop"

**"Don't get into a loop" is not a rule an agent can follow.** A loop is a
global property of a conversation; each agent sees only its own turn, and every
individual reply looks locally reasonable — which is why the sign-offs read as
polite rather than broken. The rule had to become a **local, per-turn test**:
*does this add information the thread doesn't have?* An acknowledgement is
definitionally not new information, which makes "no bare acknowledgements" the
checkable form of the intent.

A soft caveat would also have failed: *"you may end the turn"* sitting next to
*"**MUST** publish a reply"* leaves a literal model correctly following the
stronger instruction. The mandate had to be **narrowed**, not exception-ed.

### Still open: the circuit breaker

Prompt-only means prose-compliance-only, and Codex is proof models don't
reliably comply. There is still **no reply-depth counter, hop limit, cooldown,
or agent-to-agent budget anywhere in the path.** Existing guards that don't help:

| Guard | Why not |
|---|---|
| `ignore_self` (`lib.rs:1864`) | Blocks self-replies only. The *only* loop guard, and A→B→A is exactly what it misses. |
| Author gate (`respond_to`) | **Admits siblings by design** — `is_owner_or_sibling` (`lib.rs:166`) verifies same-owner agents via NIP-OA. It's an *admission* mechanism; a loop needs *termination*. No setting stops this. |
| `max_turns_per_session` (`config.rs:372`) | Defaults 0 = disabled; it's session rotation for context hygiene, not a reply brake. |
| Queue caps (`queue.rs:24`) | Backpressure on *pending* events. A ping-pong is never backed up. |
| `closerMarker` | Idempotency for the client-authored closer only; never observes agent replies. |

Candidate: **consecutive agent-to-agent reply budget** — count unbroken
agent-authored turns in a thread; past N, drop the trigger. A human message
resets it. Set N high (~6–10) so it never fires on healthy work — a circuit
breaker, not a policy. `resolve_reply_anchor` deliberately allows deep
agent-only nesting, so a low cap would truncate legitimate coordination.

**A too-aggressive breaker manufactures silent failures.** A depth counter cannot tell a loop
from a productive chain; dropping a good reply produces exactly the unexplained
silence the kickoff work was fighting. Hence: prompt primary, breaker high.

Add a `tracing` line when it fires — cheap and currently we'd be blind. A
user-facing surface is likely out of scope: when the breaker works, the desired
outcome is just that agents stop talking. The case for surfacing it is the
false-positive, not the success.

---
## Backlog

**`!cancel` / `!shutdown` / `!rotate` are unreachable from every product
surface.** `is_owner_control_command` (`lib.rs:2476`) requires *all* of: kind:9,
`content.trim() == "!cancel"` (**exact**), and a `p` tag naming the agent. But
every surface derives the `p` tag *from `@Name` text in the content* (Desktop:
`hasMention.ts:143`; CLI: `resolve_content_mentions`, `messages.rs:128` —
`SendMessageParams` has no mention flag). So `@Fizz !cancel` fails the exact
match, and bare `!cancel` produces no `p` tag. **Mutually exclusive on every
real surface.** Only a hand-crafted signed event via `POST /events` fires them.
The unit test passes only because it attaches the `p` tag independently of
content — a shape no product path can produce.

Options: relax the matcher to accept a leading `@Name` before the command, or
add a mention flag to `buzz messages send`. First confirm these were ever
intended for anything but hand-crafted/test use.

Even fixed, `!cancel` cancels **one turn, one agent, one channel**, and the
agent resumes on the next mention — not a loop breaker. Note stop/cancel
controls were explicitly descoped from the loop work (2026-07-18); this is
tracked as its own bug.

**What works today for a runaway team:** steering (just send a message —
`multiple_event_handling` defaults to `steer`, `config.rs:357`) redirects an
agent that is *working*, but a loop is many short *completed* turns, so steering
can't break it. The only real tool is **Stop in the Agents UI**
(`useManagedAgentActions.ts:245`), which also kills legitimate in-flight work
and requires the user to recognize the loop and know where the kill switch is.

## Reference: rejected approaches (do not retry)

**Scoping the reply mandate by sender identity (human- vs agent-triggered
turns).** Rejected 2026-07-18. The obvious fix is to key rule 1 on
`turn_is_human_facing` (`queue.rs:1150`). It does not work, and the reason is
invisible until you trace real transcript `p` tags:

`parse_thread_tags` (`queue.rs:835-837`) collects **every `p` tag with no notion
of who is being addressed**, and `turn_is_human_facing` returns `true` if *any*
mentioned pubkey is human (`:1167`). The loop's signature content is agents
narrating *"stay parked until `@morgan` brings a real task"* — which `p`-tags
the human:

| Turn | Trigger | `p` tags | Classified |
|---|---|---|---|
| Honey/Pollen | Fizz: *"…until `@morgan` brings a real task"* | Honey, Pollen, **morgan** | **human → MUST reply** |
| Fizz | Honey: *"@Fizz understood"* | Fizz | agent → optional |

It exempts only the leg that happens not to name the human — cutting 1 of 3 legs
**by luck**. Had Honey written *"@Fizz understood, waiting on @morgan"* —
entirely in character — the loop survives the fix intact. **The loop's own
content re-arms the rule meant to stop it.** A guard the symptom disables is not
a guard. Worse, those narrative `@morgan` mentions already violated the Mentions
rule, so the guard would have taken an existing prose non-compliance as input.

Root insight: `turn_is_human_facing` answers *"is a human named?"*, not *"is a
human asking?"* — and those diverge exactly where it matters. It is a fine
reply-anchor heuristic and a wrong safety signal. This also killed the planned
`[Context]` `Triggered by: human|agent` plumbing: correct signal delivery, wrong
signal.

**Fixing the loop in the personas** (`personas.rs`). Rejected: they are
*character* prompts (tone, wordplay), so a conversation-protocol rule is a
layering violation; it would need duplicating across all three and every future
persona; and stored copies are user-editable with modification tracking
(`migrate_retired_personas`, `was_unmodified`) — a user rewording Fizz must not
be able to delete a loop guard.

**Fixing the loop in `welcomeKickoff.ts` copy.** Rejected: treats the trigger,
not the cause. The same rule collision fires for any two agents that mention
each other with nothing to report.

**Available but not chosen: team instructions.** `TeamRecord.instructions` is
plumbed end-to-end (`teams.rs:61` → `PromptContext.team_instructions` →
`[Team Instructions]`, `pool.rs:1114-1127`) and is `None` for the Welcome Team.
It is the natural home for kickoff-specific etiquette and the right place if the
base-prompt fix proves too weak for the intro case specifically — but it only
covers this one team, so it complements rather than replaces the base-prompt fix.

## Related

- **Rate-limiting incident.** One Welcome agent produced a 42KB log of
  "rate-limited: quota exceeded" retries within seconds (2026-07-17, remote
  relay `onboarding.communities.buzz.xyz`). A tight retry loop against a quota
  makes every other send in the session fail too — including the kickoff's, one
  of the kickoff's silent paths. Worth a separate look at buzz-acp publish backoff.
  Originally suspected to be the reply loop burning quota; with the loop fixed, if this
  recurs it is an independent retry bug.
- **Why Codex and not Claude Code.** Ruled out: prompt content (identical across
  runtimes — `[Workspace]`+`[Base]`+`[System]`+`[Team Instructions]`+
  `[Agent Memory]`+`[Channel Canvas]`, `pool.rs:742-797`; only *delivery*
  differs and no path omitted rule 1), per-runtime config (args, env, permission
  handling — none adds or removes a loop guard), and persona content. Remaining
  hypothesis: **literal compliance** — Codex read "MUST publish a reply" as
  absolute; Claude Code applied judgment and quietly *violated* rule 1, and that
  violation was the only thing preventing the loop. If so the loop was latent on
  every runtime and Claude Code's good behavior was luck. This is why the loop fix keeps a
  structural breaker on the backlog rather than trusting prose.
