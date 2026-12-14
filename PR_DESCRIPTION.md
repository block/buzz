# feat(kinds): declarative event-kind registry (scope + scoping)

Implements #3167.

## Refreshed (2026-12-11)

This PR is a re-port of the original `upstream-pr/kind-registry-seam-a` branch
against today's `main` (`5ad119adf`). 193 commits touched the three files the
original PR changed since its base, so the port is a fresh read of the
current code, not a rebase.

The kind set grew in that window: new governance/Git-gate commands
(`kind:9060-9062`), an artifact kind (`kind:45010`), a send-later instruction
kind (`kind:30360`), a custom-emoji-entry kind (`kind:30180`), pin/unpin
message kinds (`kind:40010`/`40011`), and a Solo member-role kind
(`kind:9050`). All of them are now registered the same way the pre-existing
kinds are. `kind:9002` (edit-metadata)'s dynamic-scope split grew a second
admin-gated tag (`auto_join`, alongside `archived`); the extension now checks
both.

The new `groups` channel type (`buzz-groups`, upstream #10103 and #10277)
needed nothing added here. A group is a channel: it is created through the
existing `kind:9007` (`KIND_NIP29_CREATE_GROUP`) with a `channel_type` tag,
and its membership goes through the existing `kind:9000`/`kind:9001`
(put-user/remove-user). Those kinds were already in the registry before this
refresh; group-specific rules (members only, no agents, owners/admins only
add people) live downstream of the scope/scoping chokepoint this PR touches,
in `handlers::groups` and the `kind:9007` create path, and are out of scope
for a registry that only answers "what scope, what channel relationship."

One real drift surfaced along the way: `is_global_only_kind` is no longer
read only by the write path. `shared_lookups::lookup_key` (added since this
PR's base) now calls it in production, to decide whether a latest-state
read-by-author query is safe to share across concurrent identical requests,
and that call site has no `AppState` in hand. The original PR could make
`is_global_only_kind` and friends `#[cfg(test)]` adapters because nothing in
production called them directly, only `AppState.kind_registry` did. That is
no longer true, so this refresh keeps the three functions real, non-test
code, and backs all of them, plus `AppState.kind_registry`, with one
process-wide lazy singleton: `buzz_kinds::KindRegistry::builtin()`. There is
still exactly one registry instance per process; it is just reachable from a
free function as well as from `AppState`.

## Problem

Adding a new event kind means editing several places at once: the large
`required_scope_for_kind` match in `buzz-relay/src/handlers/ingest.rs`, two
separate boolean allowlists (`is_global_only_kind` / `requires_h_channel_scope`),
`is_relay_only_kind`, and the `P_GATED_KINDS` / `AUTHOR_ONLY_KINDS` /
`RESULT_GATED_KINDS` slices in `buzz-core`. One invariant this code has to
hold, that `is_global_only_kind` and `requires_h_channel_scope` never both
claim the same kind, is only checked by a runtime test today, not by the
type system.

## What this PR does

Adds a new leaf crate, `buzz-kinds`, holding a `KindDescriptor` per event
kind: the base write scope (`RequiredScope::Static`/`Dynamic`), the NIP-29
channel-scoping classification (`Scoping::{Global, ChannelRequired,
ChannelOptional}`), a read-gate field, and an authorship field.
`ingest_event_inner` now resolves each event's scope and channel scoping
through the registry instead of the old match plus the two allowlists, which
are removed.

**`Scoping` replaces the two allowlists with one enum.** The old
`is_global_only_kind` and `requires_h_channel_scope` were two independent
bools that had to be kept mutually exclusive by hand, backed by a dedicated
`global_only_and_channel_scoped_are_disjoint` regression test. With
`Scoping`, a descriptor can't be both `Global` and `ChannelRequired` at the
same time, so that invariant is now structural, not test-only. I kept the
disjointness test anyway, it just passes trivially now.

**A registry miss is the fail-closed reject.** Every kind the current match
accepts is registered. Anything else falls through to the same
`"restricted: unknown event kind"` error as before.

**One dynamic-scope kind.** `kind:9002` (NIP-29 edit-metadata) needs
`RequiredScope::Dynamic` plus a `KindExtension::required_scope` hook, because
its scope depends on whether the event carries an `archived` or `auto_join`
tag.

**One process-wide registry, two access paths.** `buzz_kinds::KindRegistry::
builtin()` is a lazily-built, process-wide singleton. `AppState::new` points
`kind_registry` at it so most call sites go through `AppState`, the same
shape the original PR had; `handlers::ingest`'s three resolver functions and
`shared_lookups::lookup_key` call `KindRegistry::builtin()` directly, since
none of them have a per-request `AppState` to thread through (see
"Refreshed" above).

## Not in this PR

The RFC (#3167) also names two more pieces of the same problem. I left both
out to keep this diff reviewable:

1. **Per-kind authorize/validate logic.** The relay has inline AND-gates
   and a `validate_*` ladder (diff/engram/agent-turn-metric/event-reminder/
   persona envelope) that could become `KindExtension::authorize`/`validate`
   hooks. `KindExtension` only has `required_scope` in this PR. The trait
   can grow those methods later with defaults, which won't break the one
   existing implementor. Some of that logic (edit-ownership and forum-vote
   validation, for example) needs more context than the ingest path
   currently threads through, so it deserves its own PR.
2. **`P_GATED_KINDS` / `AUTHOR_ONLY_KINDS` / `RESULT_GATED_KINDS`.** These
   still live on `buzz-core`'s existing slices. `KindDescriptor::read_gate`
   is declared but nothing reads it yet. This is a mechanical follow-up
   once the scope/scoping flip has landed and soaked.
3. **The `search_tsv`-NULL migration.** The RFC issue describes this as
   coupled to `P_GATED_KINDS` through a negative allowlist. That's no
   longer how it works: `migrations/0008_fresh_install_search_allowlist.sql`
   already replaced it with a positive FTS allowlist for fresh installs.
   That's a different, arguably safer design than the one the issue was
   written against, so I left it alone.
4. **`is_relay_only_kind`.** Still lives in `buzz-core` and still runs
   before the registry lookup. Relay-only kinds aren't registered in
   `buzz-kinds` in this PR. `KindDescriptor::authorship` is declared but
   unused for now.
5. `KIND_PUSH_LEASE` (30350) keeps its existing inline special case in
   `ingest_event_inner`, `required_scope_for_kind`, and `is_global_only_kind`
   rather than being registered. It's a dedicated handler with its own
   shape, and folding it in isn't needed for this PR's behavior-preservation
   goal.

None of this blocks picking it up later. `KindDescriptor` and
`KindExtension` were built with room for it, see the doc comments in
`crates/buzz-kinds/src/descriptor.rs` and `extension.rs`.

## Review focus

1. Is deferring authorize/validate logic into `KindExtension` acceptable as
   its own follow-up PR, or should more of it be bundled here given it's
   part of the same chokepoint?
2. `KindDescriptor::read_gate` is declared but not yet consumed anywhere.
   Is that an acceptable staging point, or should the read-gate flip land
   in this same PR since it's mechanical and low-risk?
3. Any objection to leaving `is_relay_only_kind` and `KIND_PUSH_LEASE`'s
   inline handling outside the registry for now, as described above?
4. Is the process-wide `KindRegistry::builtin()` singleton the right answer
   to `shared_lookups::lookup_key` needing kind classification with no
   `AppState` in hand, or would threading a reference through that call
   site (and its one caller in `api/bridge.rs`) be preferred, even though
   it's a wider, unrelated-looking diff for a scope/scoping PR?

## Testing

At the commit that lands this refresh:

- `cargo test -p buzz-relay --lib handlers::ingest`: 188 passed, 22 ignored
  (need Postgres, pre-existing, unrelated). These are the existing policy
  tests, unchanged, now running against the same three functions, which now
  resolve from the registry instead of an inline match/allowlists. That's
  the actual proof this is behavior-preserving.
- `cargo test -p buzz-relay --lib handlers::event`: 35 passed, 17 ignored
  (Postgres).
- `cargo test -p buzz-kinds`: 4 passed (no duplicate kinds, the
  `AUTHOR_ONLY_KINDS` cross-check against `buzz-core`, the edit-metadata
  archived/auto_join-tag scope split, and that `KindRegistry::builtin()` is
  a true singleton with the same contents as a fresh build).
- `cargo test -p buzz-relay --lib` (full): 1967 passed, 0 failed, 981
  ignored. The ignored tests are pre-existing (Postgres-dependent); I
  confirmed the same set is ignored, and nothing fails, on an unmodified
  checkout of current `upstream/main`.
- `cargo check --workspace --all-targets`: clean.
- `cargo clippy -p buzz-relay -p buzz-kinds -p buzz-core --all-targets -- -D warnings`: clean.
- `cargo fmt --check -p buzz-relay -p buzz-kinds -p buzz-core`: clean.
- No new `unwrap()`/`expect()`/`unsafe` in production code. The `unwrap()`s
  in `buzz-kinds` are in its own test module, and `buzz-kinds/src/lib.rs`
  has `#![forbid(unsafe_code)]`.

### Manual test

```
. ./bin/activate-hermit
cargo test -p buzz-relay -p buzz-kinds -p buzz-core
just relay
```

Then publish events of a few kinds through buzz-cli or the desktop app and
confirm scope/channel-scoping behavior is unchanged: a channel-scoped token
still can't publish kind:0/1/3, kind:9002 with an `archived` or `auto_join`
tag still needs AdminChannels, and creating a group (kind:9007 with
`channel_type: group`) still works the same as before this refresh.

## Duplicate check

Re-ran the issue's "searched, none found" claim before refreshing this:
`gh search issues --repo block/buzz "kind registry OR required_scope_for_kind"`
and `gh search prs --repo block/buzz "3167"` / `"buzz-kinds"` / `"kind registry"`.
No other open PR implements #3167.
