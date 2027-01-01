# buzz-cli Live Testing Guide

Manual testing runbook for verifying every CLI command against a local relay.
An agent or developer follows this step by step, running each command and
checking the output.

---

## 1. Prerequisites

Docker services running and healthy:

```bash
docker compose ps
# buzz-postgres   healthy
# buzz-redis      healthy
```

If not running: `just setup` from the repo root.

Tools: `jq`, `curl`, Rust toolchain.

---

## 2. Build the CLI

```bash
cargo build -p buzz-cli
```

Use `cargo run -p buzz-cli --` or the built binary at `target/debug/buzz`.

---

## 3. Start the Relay

In a separate terminal:

```bash
cd REPOS/buzz-nostr
set -a && source .env && set +a
cargo run -p buzz-relay
```

Verify:

```bash
curl -s http://localhost:3000/_liveness
# "ok" or 200 status
```

The `.env` should have `BUZZ_REQUIRE_AUTH_TOKEN=false` for local dev.

---

## 4. Mint Test Credentials

### Option A: buzz-admin (full scopes including admin)

This mints a token with all CLI-relevant scopes (including `admin:channels`)
via direct DB access. Use this for testing admin operations (archive,
delete-channel, add/remove-channel-member).

```bash
DATABASE_URL="${DATABASE_URL:?set DATABASE_URL for the local Buzz database}" \
cargo run -p buzz-admin -- mint-token \
  --name "cli-test" \
  --scopes "messages:read,messages:write,channels:read,channels:write,users:read,users:write,files:read,files:write,admin:channels"
```

This generates a keypair and prints:
- **Private key (nsec)** — save for `BUZZ_PRIVATE_KEY` testing

Export:

```bash
export BUZZ_RELAY_URL="http://localhost:3000"
export BUZZ_PRIVATE_KEY="nsec1..."   # from the mint output
```

### Scope reference

| Scope | Self-mintable | Needed for |
|-------|:---:|------------|
| `messages:read` | ✅ | `messages get`, `messages thread`, `messages search`, `feed get` |
| `messages:write` | ✅ | `messages send`, `messages edit`, `messages delete`, `reactions`, `messages vote` |
| `channels:read` | ✅ | `channels list`, `channels get`, `channels members` |
| `channels:write` | ✅ | `channels create`, `channels update`, `channels join`, `channels leave`, `channels topic`, `channels purpose` |
| `users:read` | ✅ | `users get`, `users presence` |
| `users:write` | ✅ | `users set-profile`, `users set-presence`, `users set-status` |
| `files:read` | ✅ | — |
| `files:write` | ✅ | — |
| `admin:channels` | ❌ | `channels archive`, `channels unarchive`, `channels delete`, `channels add-member`, `channels remove-member` |

---

## 5. Unit Tests

```bash
cargo test -p buzz-cli
# Expected: see cargo test -p buzz-cli for current count

cargo clippy -p buzz-cli -- -D warnings
# Expected: zero warnings
```

---

## 6. Live Testing — Command by Command

Run each command, verify exit code 0 and check output. Most commands
return JSON (pipe through `jq .` to validate). Commands are ordered so
earlier ones create resources that later ones need.

### 6.1 Channels

```bash
# channels create (stream)
buzz channels create --name "test-stream" --type stream --visibility open \
  --description "CLI test channel" | jq .
# Save the channel ID:
CHANNEL_ID=$(buzz channels create --name "test-cli" --type stream --visibility open | jq -r '.channel_id')
# Expected: {"event_id":"...","accepted":true,"message":"...","channel_id":"<uuid>"}

# channels create (forum) — needed for messages vote later
FORUM_ID=$(buzz channels create --name "test-forum" --type forum --visibility open | jq -r '.channel_id')

# channels list
buzz channels list | jq .
# Expected: [{"channel_id":"...","name":"...","channel_type":"stream","visibility":"open","labels":[],"archived":false,"description":"..."|null,"topic":null,"purpose":null,"ttl_seconds":null,"created_at":N,"updated_at":N}]
buzz channels list --visibility open | jq .
buzz channels list --member | jq .
buzz channels list --include-archived | jq .   # archived channels are hidden without this
# `visibility` is "open" or "private" from the relay's ["public"]/["private"] tag. It is null only
# when an event carries neither (older or non-Buzz relays); NIP-29 would read that as public.

# channels get
buzz channels get --channel "$CHANNEL_ID" | jq .
# Expected: {"channel_id":"...","name":"...","channel_type":"stream","visibility":"open","labels":[],"archived":false,"description":"..."|null,"topic":null,"purpose":null,"ttl_seconds":null,"created_at":N,"updated_at":N,"pubkey":"..."} or null

# channels update
buzz channels update --channel "$CHANNEL_ID" --name "test-cli-updated" \
  --description "Updated" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels topic
buzz channels topic --channel "$CHANNEL_ID" --topic "Test topic" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels purpose
buzz channels purpose --channel "$CHANNEL_ID" --purpose "Testing" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels join (may already be a member from create)
buzz channels join --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels leave
# NOTE: Fails with 400 "cannot remove the last owner" if this identity is the
# sole owner (which it is after channels create). To test leave successfully,
# first add-member a second pubkey as owner. The relay enforces ≥1 owner.
buzz channels leave --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."} (or 400 if last owner)

# Re-join so we can send messages
buzz channels join --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels archive (requires admin:channels scope)
buzz channels archive --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}

# channels unarchive
buzz channels unarchive --channel "$CHANNEL_ID" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"..."}
```

### 6.2 Canvas

```bash
# canvas set
buzz canvas set --channel "$CHANNEL_ID" --content "# Test Canvas" | jq .

# canvas set from stdin
echo "# Canvas from stdin" | buzz canvas set --channel "$CHANNEL_ID" --content - | jq .

# canvas get
buzz canvas get --channel "$CHANNEL_ID"
# Expected: raw markdown string, or: null

# canvas set guarded by the head it read
HEAD=$(buzz canvas history --channel "$CHANNEL_ID" --limit 1 | jq -r '.[0].event_id')
buzz canvas set --channel "$CHANNEL_ID" --content "# Guarded" --expected "$HEAD" | jq .
# Expected: {"event_id":"...","accepted":true,...}
buzz canvas set --channel "$CHANNEL_ID" --content "# Stale" --expected "$HEAD"; echo "exit $?"
# Expected: {"error":"conflict",...} on stderr, exit 5, canvas unchanged
```

### 6.3 Messages

```bash
# messages send
MSG=$(buzz messages send --channel "$CHANNEL_ID" --content "Hello from CLI test" | jq .)
echo "$MSG"
EVENT_ID=$(echo "$MSG" | jq -r '.event_id')

# messages send with reply + broadcast
REPLY=$(buzz messages send --channel "$CHANNEL_ID" --content "Reply" \
  --reply-to "$EVENT_ID" --broadcast | jq .)
echo "$REPLY"
REPLY_ID=$(echo "$REPLY" | jq -r '.event_id')

# messages send with mentions — @name in content is auto-resolved, no flag needed
buzz messages send --channel "$CHANNEL_ID" --content "Hey @someone" | jq .

# messages send with NIP-27 nostr:npub1… inline mention — auto-resolved to p-tag
buzz messages send --channel "$CHANNEL_ID" \
  --content "Check with nostr:npub10elfcs4fr0l0r8af98jlmgdh9c8tcxjvz9qkw038js35mp4dma8qzvjptg on this" | jq .

# messages send from stdin — safe path for content with shell metacharacters
# (backticks, $vars, code blocks) that would otherwise be expanded by the shell.
echo 'Body with `backticks` and $vars stays literal.' \
  | buzz messages send --channel "$CHANNEL_ID" --content - | jq .

# messages get
buzz messages get --channel "$CHANNEL_ID" | jq .
buzz messages get --channel "$CHANNEL_ID" --limit 5 | jq .

# messages thread from the root, a reply, and a canonical link
buzz messages thread --channel "$CHANNEL_ID" --event "$EVENT_ID" | jq .
buzz messages thread --channel "$CHANNEL_ID" --event "$REPLY_ID" | jq .
buzz messages thread \
  --link "buzz://message?channel=$CHANNEL_ID&id=$REPLY_ID&thread=$EVENT_ID" | jq .

# messages search
buzz messages search --query "Hello" | jq .
buzz messages search --query "CLI test" --limit 5 | jq .

# messages edit
buzz messages edit --event "$EVENT_ID" --content "Edited by CLI test" | jq .
# Explicit removal stays removed in a subsequent text edit.
buzz messages edit --event "$EVENT_ID" --content "Remove attached files" --clear-attachments | jq .
buzz messages edit --event "$EVENT_ID" --content "Still no attachments" | jq .

# messages delete
buzz messages delete --event "$REPLY_ID" | jq .
```

### 6.4 Diff Messages

```bash
# messages send-diff from stdin
echo '--- a/foo.rs
+++ b/foo.rs
@@ -1,3 +1,3 @@
-fn old() {}
+fn new() {}' | buzz messages send-diff \
  --channel "$CHANNEL_ID" \
  --diff - \
  --repo "https://github.com/example/repo" \
  --commit "abcdef1234567890abcdef1234567890abcdef12" | jq .

# messages send-diff with metadata
echo "diff content" | buzz messages send-diff \
  --channel "$CHANNEL_ID" \
  --diff - \
  --repo "https://github.com/example/repo" \
  --commit "abcdef1234567890abcdef1234567890abcdef12" \
  --file "src/main.rs" \
  --lang "rust" \
  --description "Refactored main" | jq .

# messages send-diff with branch + PR metadata
echo "diff content" | buzz messages send-diff \
  --channel "$CHANNEL_ID" \
  --diff - \
  --repo "https://github.com/example/repo" \
  --commit "abcdef1234567890abcdef1234567890abcdef12" \
  --parent-commit "1234567890abcdef1234567890abcdef12345678" \
  --source-branch "feature/cli" \
  --target-branch "main" \
  --pr 42 | jq .
```

### 6.5 Reactions

```bash
# Send a message to react to
REACT_MSG=$(buzz messages send --channel "$CHANNEL_ID" --content "React to this")
REACT_ID=$(echo "$REACT_MSG" | jq -r '.event_id')

# reactions add
buzz reactions add --event "$REACT_ID" --emoji "👍" | jq .

# reactions get
buzz reactions get --event "$REACT_ID" | jq .
# Expected: {"reactions":[{"emoji":"...","count":N,"pubkeys":["..."]}]}

# reactions remove
buzz reactions remove --event "$REACT_ID" --emoji "👍" | jq .
```

### 6.6 DMs

```bash
# dms list
buzz dms list | jq .
# Expected: [{"dm_id":"...","participants":["..."],"created_at":N}]

# dms open (needs a real pubkey — use your own or a test one)
# Get your own pubkey first:
MY_PUBKEY=$(buzz users get | jq -r '.[0].pubkey // empty')
echo "My pubkey: $MY_PUBKEY"

# dms open with a synthetic pubkey (relay will create the user)
DM_RESULT=$(buzz dms open --pubkey "0000000000000000000000000000000000000000000000000000000000000001")
echo "$DM_RESULT" | jq .
# Expected: {"event_id":"...","accepted":true,"message":"...","dm_id":"<uuid>"}
DM_ID=$(echo "$DM_RESULT" | jq -r '.dm_id')

# dms add-member (requires messages:write scope — NOT admin:channels)
buzz dms add-member --channel "$DM_ID" \
  --pubkey "0000000000000000000000000000000000000000000000000000000000000002" | jq .
```

### 6.7 Users & Presence

```bash
# users get — own profile (0 pubkeys)
buzz users get | jq .
# Expected: [{...profile...}] — always returns an array, even for single results

# users get — single pubkey
buzz users get --pubkey "$MY_PUBKEY" | jq .

# users get — batch (2+ pubkeys)
buzz users get --pubkey "$MY_PUBKEY" --pubkey "$MY_PUBKEY" | jq .

# users set-profile
buzz users set-profile --name "CLI Test Agent" --about "Testing buzz-cli" | jq .

# users presence
buzz users presence --pubkeys "$MY_PUBKEY" | jq .

# users set-presence
buzz users set-presence --status online | jq .
buzz users set-presence --status away | jq .
buzz users set-presence --status offline | jq .
# Note: set-presence may fail — the HTTP bridge rejects kind:20001; presence is WebSocket-only

# users set-status — NIP-38 kind:30315 on the d:general coordinate
buzz users set-status --text "reviewing PRs" --emoji "🔍" | jq .
buzz users set-status --text "no emoji this time" | jq .

# users set-status — emoji-only status (intentional: text is blank, emoji is kept)
buzz users set-status --text "" --emoji "🎶" | jq .

# users set-status --clear — removes the status (empty content, d:general only)
buzz users set-status --clear | jq .

# --clear is mutually exclusive with --text/--emoji
buzz users set-status --clear --text "nope" 2>&1; echo "exit: $?"
# Expected: exit 1 — clap conflict error
```

### 6.8 Channel Members (add/remove require admin:channels)

```bash
# channels add-member
buzz channels add-member --channel "$CHANNEL_ID" \
  --pubkey "0000000000000000000000000000000000000000000000000000000000000001" \
  --role member | jq .

# channels members
buzz channels members --channel "$CHANNEL_ID" | jq .
# Expected: [{"pubkey":"...","role":"..."}]

# channels remove-member
buzz channels remove-member --channel "$CHANNEL_ID" \
  --pubkey "0000000000000000000000000000000000000000000000000000000000000001" | jq .
```

### 6.9 Workflows

```bash
# workflows create
# NOTE: trigger uses `on:` tag (serde internally tagged enum).
# Valid triggers: message_posted, reaction_added, diff_posted, schedule, webhook
# Steps use `action:` tag: send_message, send_dm, set_channel_topic, add_reaction, etc.
WF=$(buzz workflows create --channel "$CHANNEL_ID" \
  --yaml 'name: test-wf
trigger:
  on: webhook
steps:
  - id: step1
    action: send_message
    text: "Hello from workflow"' | jq .)
echo "$WF"
WF_ID=$(echo "$WF" | jq -r '.workflow_id')

# workflows list
buzz workflows list --channel "$CHANNEL_ID" | jq .

# workflows get
buzz workflows get --workflow "$WF_ID" | jq .
# Expected: {"workflow_id":"...","content":"<yaml>","created_at":N,"pubkey":"..."} or null

# workflows update (requires --channel)
buzz workflows update --channel "$CHANNEL_ID" --workflow "$WF_ID" \
  --yaml 'name: test-wf-updated
trigger:
  on: webhook
steps:
  - id: step1
    action: send_message
    text: "Updated"' | jq .

# workflows trigger
# NOTE: May return 400 "workflow not found" — the relay indexes workflow
# definitions into a DB table asynchronously. If the definition event hasn't
# been indexed yet, the trigger handler won't find it.
buzz workflows trigger --workflow "$WF_ID" | jq .

# workflows runs
buzz workflows runs --workflow "$WF_ID" | jq .
# Expected: [] — relay stores runs in DB, not as Nostr events; empty is normal

# workflows approve — requires a workflow run waiting for approval
# This is hard to test ad-hoc without a workflow that has an approval gate.
# Test the validation instead:
buzz workflows approve --token "00000000-0000-0000-0000-000000000000" 2>&1 || true
# Should fail with relay error (token not found), not a validation error
# To test the deny path: buzz workflows approve --token <UUID> --approved false

# workflows delete
buzz workflows delete --workflow "$WF_ID" | jq .
```

### 6.10 Feed

```bash
buzz feed get | jq .
buzz feed get --limit 5 | jq .
# Expected: complete signed Nostr events with
# {id,pubkey,kind,content,created_at,sig,tags}, sorted newest-first
```

### 6.11 Forum & Voting

```bash
# Send a forum post (kind 45001) to the forum channel
FORUM_POST=$(buzz messages send --channel "$FORUM_ID" \
  --content "Forum post for vote testing" --kind 45001 | jq .)
echo "$FORUM_POST"
FORUM_EVENT_ID=$(echo "$FORUM_POST" | jq -r '.event_id')

# messages vote (up)
buzz messages vote --event "$FORUM_EVENT_ID" --direction up | jq .

# messages vote (down)
buzz messages vote --event "$FORUM_EVENT_ID" --direction down | jq .
```

### 6.12 Notes (NIP-23 long-form, kind:30023)

Editable team-knowledge notes keyed by `(kind:30023, you, d=slug)`. `set` is an
idempotent upsert; `rm` is a NIP-09 a-tag deletion. Output is plain text (refs),
not JSON — except `get`/`ls`, which emit JSON.

```bash
# set (first publish — --title required, body from stdin)
cat <<'EOF' | buzz notes set --name dco-check --title "DCO Check" \
  --summary "How we verify DCO" --tag dco --tag ci --content -
Run `git log --format='%(trailers:key=Signed-off-by)'` ...
EOF
# → prints event_id / naddr / coordinate / slug / title

# set (edit — omit --title to carry it forward; published_at preserved)
echo "Updated body." | buzz notes set --name dco-check --content -

# get by name (own author resolves directly; cross-author #d query otherwise)
buzz notes get --name dco-check | jq .
buzz notes get --name dco-check --content-only

# get by naddr (exact coordinate; paste the naddr from a set/get above)
buzz notes get --naddr "$NADDR" | jq .

# ls (own by default; --author all across the team; --tag filters)
buzz notes ls | jq .
buzz notes ls --tag dco | jq .
buzz notes ls --author all --limit 10 | jq .

# rm (NIP-09 a-tag deletion; subsequent get must 404)
buzz notes rm --name dco-check
# → prints deleted <coordinate> / deletion <event-id>
buzz notes get --name dco-check   # exits non-zero: not found

# rm of a slug you never published → NotFound, no kind:5 emitted
buzz notes rm --name does-not-exist   # exits non-zero
```


### 6.13 Membership authority (NIP-MA)

Start the relay with `BUZZ_MEMBERSHIP_AUTHORITY_ENABLED=true`. Use four
identities: `$AUTHORITY`, `$CREATOR`, `$JOINER`, `$MEMBER` (hex pubkeys; the
bracket on each line names whose `BUZZ_PRIVATE_KEY` runs it). Every list is the
whole list; `--valid-until` takes a unix time or a duration. A publish in the
same second as a list an operator took down gets `NotNewer` from the relay: run
it again. The outputs below are from a run against a local relay; ids are
shortened to `…`.

```bash
# 1. Open channel
# [creator] create it; refused before sending if NIP-11 lacks
# "buzz-membership-authority", and fails unless the kind:39000 names the key
CH=$(buzz channels create --name ops --type stream --visibility open \
  --membership-authority "$AUTHORITY" | jq -r .channel_id)
# {"accepted":true,"channel_id":"2a809196-…","event_id":"a68a94f3…","message":""}

# [authority] first list
buzz members publish --channel "$CH" --owner "$CREATOR" --member "$MEMBER" --valid-until 7d
# {"accepted":true,"event_id":"8ea8890c…","message":""}

# [joiner] a join is stored, not applied
buzz channels join --channel "$CH"
# {"accepted":true,"event_id":"e0ba9559…","message":"pending: e0ba9559…"}

# [authority] the relay answers the channel's current authority with the
# requests still pending, an open channel included, so the rows are confirmed.
# One shape always, keys in the order the CLI prints them (alphabetical):
# {complete, events_read, message?, pages_read, reason?, requests}
REQ=$(buzz requests list --channel "$CH" | jq -r '.requests[0].request_id')
# {"complete":true,"events_read":1,"pages_read":2,"requests":[
#  {"action":"join","content":"","created_at":1797398533,"kind":9021,"pending_confirmed":true,
#   "pubkey":"$JOINER","request_id":"e0ba9559…","role":null,"targets":["$JOINER"]}]}

# [authority] approving before a list carries the change: exit 2
buzz requests decide --request "$REQ" --approve-all
# {"error":"relay_error","message":"relay error 400: invalid: the cited list was accepted before the request was stored","retryable":false}

# [authority] publish the change, decide, and nothing is pending
buzz members publish --channel "$CH" --from-current --member "$JOINER" --valid-until 7d
# {"accepted":true,"event_id":"ea563ded…","message":""}
buzz requests decide --request "$REQ" --approve-all --reason welcome
# {"accepted":true,"event_id":"d5c14655…","message":""}
buzz requests list --channel "$CH"
# {"complete":true,"events_read":0,"pages_read":1,"requests":[]}

# [creator] an add is a request too
REQ2=$(buzz channels add-member --channel "$CH" --pubkey "$AUTHORITY" | jq -r .event_id)
# {"accepted":true,"event_id":"ba546052…","message":"pending: ba546052…"}
# [authority] a key the request doesn't name: exit 1
buzz requests decide --request "$REQ2" --approve "$JOINER"
# {"error":"user_error","message":"$JOINER is not named by the request (its targets: $AUTHORITY)","retryable":false}
# [creator] only the authority decides: exit 1
buzz requests decide --request "$REQ2" --decline-all
# {"error":"user_error","message":"channel 2a809196-…'s membership authority is $AUTHORITY, not this identity ($CREATOR); only the authority decides its requests","retryable":false}
# [authority] a decline cites no list
buzz requests decide --request "$REQ2" --decline "$AUTHORITY" --reason "not needed"
# {"accepted":true,"event_id":"dd876336…","message":""}

# [authority] remove someone
buzz members publish --channel "$CH" --from-current --remove "$MEMBER" --valid-until 1d
# {"accepted":true,"event_id":"683e3af2…","message":""}
buzz channels members --channel "$CH"   # [creator]
# [{"pubkey":"$CREATOR","role":"owner"},{"pubkey":"$JOINER","role":"member"}]
# [creator] anyone but the authority is refused before signing: exit 1
buzz members publish --channel "$CH" --owner "$CREATOR" --valid-until 1d
# {"error":"user_error","message":"channel 2a809196-…'s membership authority is $AUTHORITY, not this identity ($CREATOR)","retryable":false}

# 2. Private channel whose authority isn't a member: no --type, --creator or
# --community. The creator reads the kind:39000 until the first list, the
# authority always, and the authority reads the relay's pending set.
P=$(buzz channels create --name svc --type stream --visibility private \
  --membership-authority "$AUTHORITY" | jq -r .channel_id)   # [creator]
# {"accepted":true,"channel_id":"9db62b7d-…","event_id":"26e3fadb…","message":""}
buzz members publish --channel "$P" --owner "$CREATOR" --member "$MEMBER" --valid-until 1d   # [authority]
# {"accepted":true,"event_id":"438a72b0…","message":""}
buzz channels add-member --channel "$P" --pubkey "$JOINER" --role guest   # [member]
# {"accepted":true,"event_id":"e6870da3…","message":"pending: e6870da3…"}
buzz requests list --channel "$P"   # [authority]: no note
# {"complete":true,"events_read":1,"pages_read":2,"requests":[
#  {"action":"add","content":"","created_at":1797398534,"kind":9000,"pending_confirmed":true,
#   "pubkey":"$MEMBER","request_id":"e6870da3…","role":"guest","target_roles":{"$JOINER":"guest"},
#   "targets":["$JOINER"]}]}
buzz members publish --channel "$P" --from-current --guest "$JOINER" --valid-until 1d   # [authority]
buzz requests decide --request e6870da3… --approve-all                                  # [authority] (cites its newest list; --list <id> names another)
# {"accepted":true,"event_id":"aa4f4b66…","message":""}
buzz channels members --channel "$P"   # [creator]
# [{"pubkey":"$CREATOR","role":"owner"},{"pubkey":"$MEMBER","role":"member"},{"pubkey":"$JOINER","role":"guest"}]

# 3. Private channel whose creator is its own authority: every list it signs
# names its own key, and lists in the same second still order
S=$(buzz channels create --name self-run --type forum --visibility private \
  --membership-authority "$CREATOR" | jq -r .channel_id)   # [creator]
buzz members publish --channel "$S" --owner "$CREATOR" --member "$MEMBER" --valid-until 1d   # [creator]
buzz members publish --channel "$S" --from-current --admin "$MEMBER" --valid-until 1d        # [creator]
buzz raw query "{\"kinds\":[39002],\"#d\":[\"$S\"],\"limit\":1}" | jq -c '.[0].tags[] | select(.[0] != "p")'
# ["d","ade0c819-…"] ["t","forum"] ["P","$CREATOR"] ["community","0649da4a-…"]
# ["valid_until","1797484935"] ["membership_authority","$CREATOR"]
buzz channels add-member --channel "$S" --pubkey "$JOINER"   # [member]: pending:
buzz requests list --channel "$S"   # [creator]: one add in .requests, pending_confirmed true (the relay answered the authority)
buzz requests decide --request ee6b1f6e… --decline-all --reason "no thanks"   # [creator]
# {"accepted":true,"event_id":"d9d66f16…","message":""}

# A creator-authority's handoff carries exactly one membership_authority tag:
# the next key or none, never its own key as well
H=$(buzz channels create --name relay-me --type stream --visibility private \
  --membership-authority "$CREATOR" | jq -r .channel_id)   # [creator]
buzz members publish --channel "$H" --owner "$CREATOR" --member "$MEMBER" --valid-until 1d   # [creator]
buzz members publish --channel "$H" --from-current --valid-until 1d --hand-off "$AUTHORITY"  # [creator]
# {"accepted":true,"event_id":"f0d7405e…","message":""}
buzz raw query "{\"kinds\":[39002],\"#d\":[\"$H\"],\"authors\":[\"$CREATOR\"],\"limit\":1}" \
  | jq -c '[.[0].tags[] | select(.[0] == "membership_authority")]'
# [["membership_authority","$AUTHORITY"]]
# The current list is the creator's handoff naming $AUTHORITY, which builds on it.
buzz members publish --channel "$H" --from-current --guest "$JOINER" --valid-until 1d   # [authority]: accepted
buzz members publish --channel "$H" --from-current --valid-until 1d   # [creator]: exit 1
# {"error":"user_error","message":"channel d97f1a34-…'s membership authority is $AUTHORITY, not this identity ($CREATOR)","retryable":false}
N=$(buzz channels create --name back --type stream --visibility open \
  --membership-authority "$CREATOR" | jq -r .channel_id)   # [creator]
buzz members publish --channel "$N" --owner "$CREATOR" --valid-until 1d                      # [creator]
buzz members publish --channel "$N" --from-current --valid-until 1d --hand-off none          # [creator]
# {"accepted":true,"event_id":"b9b3efa1…","message":""}
# the same query on $N: [["membership_authority","none"]]
buzz channels join --channel "$N"   # [joiner]: applied, message "" (not pending:)

# 4. Ordinary channel: its kind:39000 carries the community; no requests
O=$(buzz channels create --name plain --type stream --visibility open | jq -r .channel_id)   # [creator]
buzz raw query "{\"kinds\":[39000],\"#d\":[\"$O\"]}" | jq -c '.[0].tags[] | select(.[0] == "community")'
# ["community","0649da4a-…"]
buzz channels join --channel "$O"   # [member]: applied, message ""
buzz requests list --channel "$O"   # [creator]: exit 1
# {"error":"user_error","message":"channel 377174b1-… has no membership authority, so it has no membership requests: the relay applies joins, adds, removals and leaves directly","retryable":false}

# 5. Upgrade (the community is copied from that kind:39000), then hand off
# the roster is the channel's current kind:39002 (the relay's own here), read from the writer
buzz members publish --channel "$O" --from-current --valid-until 1d --upgrade "$AUTHORITY"   # [creator]
# {"accepted":true,"event_id":"81b0f626…","message":""}
buzz channels join --channel "$O"   # [joiner]: pending:
buzz requests list --channel "$O"   # [authority]: only the join made after the upgrade
# {"complete":true,...,"requests":[{"action":"join","kind":9021,...,"pending_confirmed":true,"pubkey":"$JOINER","request_id":"b2c56596…",...}]}
# The join the relay applied before the upgrade is no request, so the authority
# is not served it; a plain member reads it as an event and sees it listed with
# pending_confirmed false, as every best-effort row is, and `requests list`
# prints a note on stderr about those rows, which starts
# `note: some entries (pending_confirmed: false) are requests no decision you can read names, ...`
# Both reads of `requests list` are from the writer, the channel's authority
# first and then the request pages, so a page from before this upgrade is never
# paired with the authority it set. It pages back past settled requests (the
# authority's own included) by `until`; one that stops at the 20-page cap, or at
# a page of requests all in one second, prints "complete":false with a "reason"
# ("page_cap" or "same_second") and a "message", in the same object, and the
# same warning on stderr as a {"warning":"requests_incomplete",...} line.
# The current list is still the creator's upgrade list naming $AUTHORITY: it leaves
# $AUTHORITY the authority, so --from-current builds on it.
buzz members publish --channel "$O" --from-current --valid-until 1d --hand-off "$MEMBER"   # [authority]
# {"accepted":true,"event_id":"87862d46…","message":""}
buzz members publish --channel "$O" --from-current --valid-until 1d   # [authority]: exit 1
# {"error":"user_error","message":"channel 377174b1-…'s membership authority is $MEMBER, not this identity ($AUTHORITY)","retryable":false}
buzz members publish --channel "$O" --from-current --valid-until 1d --hand-off none   # [member]
# {"accepted":true,"event_id":"fa017eb6…","message":""}
buzz channels join --channel "$O"   # [creator]: applied again, message "" (not pending:)
```

---

## 7. Error Path Testing

Verify the CLI produces correct JSON on stderr and correct exit codes.

```bash
# Exit 1: Invalid UUID
buzz channels get --channel "not-a-uuid" 2>&1; echo "exit: $?"
# stderr: {"error":"user_error","message":"invalid UUID: not-a-uuid"}
# exit: 1

# Exit 1: Invalid hex64
buzz messages delete --event "not-hex" 2>&1; echo "exit: $?"
# stderr: {"error":"user_error","message":"must be a 64-character hex string: not-hex"}
# exit: 1

# Exit 1: Invalid --type value (clap validates the enum — multi-line error)
buzz channels create --name x --type invalid --visibility open 2>&1; echo "exit: $?"
# stderr: {"error":"user_error","message":"error: invalid value 'invalid' for '--type <CHANNEL_TYPE>'\n  [possible values: stream, forum]\n..."}
# exit: 1

# Exit 1: Invalid --direction value
buzz messages vote --event "$(printf '0%.0s' {1..64})" \
  --direction sideways 2>&1; echo "exit: $?"
# exit: 1

# Exit 1: Empty body guard
buzz users set-profile 2>&1; echo "exit: $?"
# exit: 1 (at least one field required)

# Exit 3: No auth configured
env -u BUZZ_PRIVATE_KEY \
  cargo run -p buzz-cli -- channels list 2>&1; echo "exit: $?"
# stderr: {"error":"auth_error","message":"auth error: BUZZ_PRIVATE_KEY is required (use --private-key or set env var)"}
# exit: 3

# Not-found returns null, not an error (exit 0)
buzz channels get --channel "00000000-0000-0000-0000-000000000000"
# stdout: null
# exit: 0
```

---

## 8. Auth Testing

Test authentication.

```bash
# Private key (BUZZ_PRIVATE_KEY)
BUZZ_PRIVATE_KEY="nsec1..." buzz channels list | jq .
# Should succeed

# No auth → exit 3
env -u BUZZ_PRIVATE_KEY \
  cargo run -p buzz-cli -- channels list 2>&1; echo "exit: $?"
# stderr: {"error":"auth_error","message":"auth error: BUZZ_PRIVATE_KEY is required (use --private-key or set env var)"}
# exit: 3
```

---

## 9. Cleanup

```bash
# Delete test channels
buzz channels delete --channel "$CHANNEL_ID" | jq .
buzz channels delete --channel "$FORUM_ID" | jq .
```

---

## 10. Checklist

| # | Command | Tested | Notes |
|---|---------|:------:|-------|
| 1 | `messages send` | ☐ | Basic, reply, broadcast, mentions, stdin |
| 2 | `messages send-diff` | ☐ | Stdin, metadata, branch/PR |
| 3 | `messages edit` | ☐ | |
| 4 | `messages delete` | ☐ | |
| 5 | `messages get` | ☐ | With limit |
| 6 | `messages thread` | ☐ | |
| 7 | `messages search` | ☐ | With limit |
| 8 | `messages vote` | ☐ | Up and down |
| 9 | `channels list` | ☐ | With visibility, member |
| 10 | `channels get` | ☐ | |
| 11 | `channels create` | ☐ | Stream and forum |
| 12 | `channels update` | ☐ | |
| 13 | `channels topic` | ☐ | |
| 14 | `channels purpose` | ☐ | |
| 15 | `channels join` | ☐ | |
| 16 | `channels leave` | ☐ | |
| 17 | `channels archive` | ☐ | Needs admin:channels |
| 18 | `channels unarchive` | ☐ | Needs admin:channels |
| 19 | `channels delete` | ☐ | Needs admin:channels |
| 20 | `channels members` | ☐ | |
| 21 | `channels add-member` | ☐ | Needs admin:channels |
| 22 | `channels remove-member` | ☐ | Needs admin:channels |
| 23 | `canvas get` | ☐ | |
| 24 | `canvas set` | ☐ | Direct, stdin and `--expected` |
| 25 | `reactions add` | ☐ | |
| 26 | `reactions remove` | ☐ | |
| 27 | `reactions get` | ☐ | |
| 28 | `dms list` | ☐ | |
| 29 | `dms open` | ☐ | |
| 30 | `dms add-member` | ☐ | Needs messages:write |
| 31 | `users get` | ☐ | Self, single, batch |
| 32 | `users set-profile` | ☐ | |
| 33 | `users presence` | ☐ | |
| 34 | `users set-presence` | ☐ | online, away, offline |
| 35 | `workflows list` | ☐ | |
| 36 | `workflows create` | ☐ | |
| 37 | `workflows update` | ☐ | |
| 38 | `workflows delete` | ☐ | |
| 39 | `workflows trigger` | ☐ | |
| 40 | `workflows runs` | ☐ | |
| 41 | `workflows get` | ☐ | |
| 42 | `workflows approve` | ☐ | Validation only (needs approval gate); bare = approve, `--approved false` = deny |
| 43 | `feed get` | ☐ | |
| 44 | `social publish` | ☐ | |
| 45 | `social set-contacts` | ☐ | |
| 46 | `social event` | ☐ | |
| 47 | `social notes` | ☐ | |
| 48 | `social contacts` | ☐ | |
| 49 | `repos create` | ☐ | |
| 50 | `repos get` | ☐ | |
| 51 | `repos list` | ☐ | |
| 52 | `repos protect list` | ☐ | Empty/populated rules; unknown rules visible; malformed rule reported in validation_error |
| 53 | `repos protect set` | ☐ | Create and replace complete exact-ref rule; verify metadata is preserved |
| 54 | `repos protect remove` | ☐ | Remove exact ref; missing rule → NotFound |
| 55 | `upload file` | ☐ | |
| 56 | `pack validate` | ☐ | Local, no relay |
| 57 | `pack inspect` | ☐ | Local, no relay |
| 58 | `notes set` | ☐ | First publish, edit/carry, --clear-tags, ambiguity, empty-stdin guard |
| 59 | `notes get` | ☐ | By name, by naddr, --content-only, cross-author, ambiguous → exit 1 |
| 60 | `notes ls` | ☐ | Own, --author all, --tag, --limit |
| 61 | `notes rm` | ☐ | Delete→get 404, double-delete idempotent, missing slug → NotFound |
| 62 | `users set-status` | ☐ | Text+emoji, text only, emoji-only (`--text ""`), `--clear`, `--clear` + `--text` → exit 1 |
| 63 | `raw query` | ☐ | Single filter, filter array, stdin (`-`), non-object filter → exit 1 |
| 64 | `raw publish` | ☐ | `--kind/--tag/--content`, `--event-json`, `auth` tag refused → exit 1 |
| 65 | `channels create --membership-authority` | ☐ | Open and private; refused without the NIP-11 extension |
| 66 | `members publish` | ☐ | Named members, `--from-current`/`--remove`, `--type`/`--creator` for a non-member's first list, `--hand-off <key\|none>`, `--upgrade` |
| 67 | `requests list` | ☐ | Pending join and add; empty after decide |
| 68 | `requests decide` | ☐ | `--approve-all` after a list, before a list → exit 2, `--decline` with no list, unknown target → exit 1 |
