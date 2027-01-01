NIP-GG
======

Git Governance Commands, Evidence and Grants
--------------------------------------------

`draft` `optional` `relay`

**Depends on**: NIP-01, NIP-34 (repository announcements), NIP-42 or NIP-98
(authentication). Interacts with NIP-29 (the channel a repository is bound
to), NIP-OA (an agent's owner) and [NIP-FI](NIP-FI.md) (who counts as a
person).

This NIP defines the wire format of four kinds that let a community govern
changes to the NIP-34 repositories it hosts:

| Kind | Name | Signer | Stored as an event |
|------|------|--------|--------------------|
| `9060` | Governance command | member | No |
| `9061` | Git evidence | reviewer or check producer | No |
| `9062` | Git grant command | agent owner, or admin to revoke | No |
| `39010` | Governance state | relay | No; returned by a query |

The three client kinds are **direct commands**: the relay validates and
applies each one in a single transaction that also appends a private,
hash-chained audit entry, then answers `OK`. It never stores them as ordinary
events, never fans them out, and never returns them from `REQ`, `COUNT` or
search. A client MUST NOT expect to read one back by subscription. `39010` is
relay-only: a relay MUST reject one a client submits.

What the relay decides when a governed push lands (which requirements apply,
how reviews and checks count, the receipts it writes) is described in
[docs/git-governance.md](../git-governance.md) and the product contract in
[VISION_GOVERNANCE.md](../../VISION_GOVERNANCE.md). This NIP defines only
what goes over the wire.

Buzz follows at most 16 links when resolving NIP-34 ancestry for reads. A
linear series can contain 17 patches, including the patch being read. A
link beyond the bound withholds that patch from every reader, including
its author and channel members, even if the patch has its own repository
tag. See the [governance guide](../git-governance.md#nip-34-ancestry-limit).

## Conventions

- A **key** or **event ID** is 64 lowercase hexadecimal characters. Uppercase
  is invalid.
- A **repository coordinate** is `30617:<owner key>:<name>`, the NIP-34
  announcement's address. `name` is 1-64 bytes of `A-Z a-z 0-9 . _ -`, does
  not start with `.`, and does not contain `..`.
- An **identifier** (rule ID, label name or value, check name) is 1-128 bytes
  of `A-Z a-z 0-9 . _ - /`.
- A **ref pattern** is a full ref starting with `refs/`. A segment may be `*`,
  and the last segment may be `**`.
- `community` is the UUID of the community the event is for. The signature
  binds it, so an event cannot be replayed into another community. A relay
  MUST reject an event whose `community` is not the community the request
  resolved to.
- Content is JSON of at most 65,536 bytes. A relay MUST reject content with a
  duplicate object key at any depth, an unknown field, an unknown `type` or
  `op`, or a `version` not defined for that kind and body type. Version `2`
  is for `9061` check runs (`check_run`) only. Checks without a run (`check`),
  approvals and other client commands use version `1`. Two clients must
  never read different meanings from the same bytes.
- Each named tag appears exactly once with exactly one value. A relay MUST
  reject a missing, repeated or malformed one, and any tag not listed for the
  kind. The three client kinds may carry an optional NIP-OA `auth` tag.
  An event with more than one `auth` tag supplies no valid owner
  attestation under [NIP-OA](NIP-OA.md). The relay still applies the
  normal authorization checks, including any recorded owner link.
- A relay MUST reject a command or evidence whose `created_at` is more than
  120 seconds from its own clock, with two exceptions. Both exceptions
  apply only within 15 minutes of the relay clock. Live ingest rejects
  events outside that window. Within it, a relay MUST answer
  `OK true` for an event it already accepted. It MUST also answer `OK true`
  for a check status that repeats a recorded status or reports `pending`
  after a terminal status for the same producer, check, bound subject and
  run, even if the event ID is new. Neither exception appends an audit row
  or applies the event again.
- The relay MUST reject all three client kinds from a credential that is
  limited to particular channels.

## Governance command (`kind:9060`)

Replaces one whole governance document, compare-and-swap on its current head.

```jsonc
{
  "kind": 9060,
  "pubkey": "<author>",
  "created_at": 1769990000,
  "tags": [
    ["community", "<community UUID>"],
    ["d", "<document address>"],
    ["prev", "absent" | "<event ID of the current 39010 head>"]
  ],
  "content": "{\"version\":1,\"body\":{...}}"
}
```

`prev` is `absent` to create a document, or the event ID of the `39010` head
the author read. A relay MUST reject the command if the document's head
differs. `absent` never recreates a document that was created once.

### Documents

| `d` | `body.type` | Who may write it |
|-----|-------------|------------------|
| `floor` | `floor` | A community admin |
| `trusted` | `trusted` | A community admin |
| `labels:<repo>` | `labels` | A community admin |
| `rules:<repo>` | `rules` | An admin of the repository's channel |
| `bind:<repo>` | `bind` | Admin authority in the current channel and direct admin authority in the destination |

For a community document, an agent and its recorded owner must both be
community admins. For `rules` and the current-channel check on `bind`, an
agent may administer the channel directly or use a live `manage` grant
(`kind:9062`) from an owner who administers that channel, provided no
delegation cap in `floor` lowers the repository's ceiling below `manage`.
For `bind`, the signer must also administer the destination in their own
right. An expired grant can no longer authorize an edit. The accepted
document stays in force.

```jsonc
// floor: community-wide requirements, label schema and the grant lifetime cap
{"version":1,"body":{"type":"floor",
  "rules":[<rule>],
  "labels":{"<label>":{"values":["<value>"],"default":"<value>"|null,"max_grant":{"<value>":"read"|"push"|"manage"}}},
  "max_grant_seconds":3600}}

// trusted: which keys may report each named check
{"version":1,"body":{"type":"trusted","checks":{"ci/test":["<key>"]}}}

// labels: one repository's protected-label values
{"version":1,"body":{"type":"labels","values":{"<label>":"<value>"}}}

// rules: one repository's additional requirements
{"version":1,"body":{"type":"rules","rules":[<rule>]}}

// bind: move the repository to another channel
{"version":1,"body":{"type":"bind","channel":"<channel UUID>"}}
```

A **rule** applies when a ref matches one of its patterns, and every listed
requirement must then pass:

```jsonc
{"id":"main","refs":["refs/heads/main"],"labels":{},"require":[<requirement>]}
```

| Requirement | Meaning |
|-------------|---------|
| `{"type":"admin_push"}` | The pusher is a channel admin |
| `{"type":"no_force"}` | Non-fast-forward updates are refused |
| `{"type":"no_delete"}` | Deletion is refused |
| `{"type":"review","count":N,"group":null}` | N distinct human approvals (1-128) |
| `{"type":"fresh_target","required":true\|false}` | Whether approvals must have seen the current tip. Strict when absent; at most one per rule |
| `{"type":"check","name":"<check>","context":"commit\|target\|merge","producer":"<key>"}` | A current run of that check passed, from the producers below. `context` defaults to `commit`; `producer` is optional |
| `{"type":"codeowners"}` | Reserved |
| `{"type":"signed_commits"}` | Every commit the update brings to the ref carries a valid [NIP-GS](NIP-GS.md) signature, by any key |

Limits: at most 128 rules, each with 1-32 patterns and 1-32 requirements,
and unique `id`s. `labels` on a rule selects repositories by label and is
allowed only in `floor`, where every value it names must be in the floor's
schema. A floor has at most 128 label definitions with 1-128 values each,
`default` must be one of them, and optional `max_grant` maps label values in
`values` to a grant level (`read`, `push` or `manage`). Omitting `max_grant` or
setting it to `{}` sets no cap. Only omission preserves legacy floor bytes.
The relay signs the submitted content verbatim, so older readers reject
even an empty `max_grant` map as an unknown field. When a
repository's effective labels (its `labels:<repo>` head, or the floor's
defaults when absent) match more than one `max_grant` entry, the lowest
level applies. `max_grant_seconds` is 1 to 31,536,000.
`trusted` names at most 128 checks with 1-128 keys each. A `labels` document
has at most 128 entries, and the relay MUST reject a value outside the
floor's schema.

`codeowners` and a `review` with a non-null `group` parse, but a relay that
cannot evaluate them MUST reject a new command naming them. A stored document
that names one denies the refs it covers.

For `signed_commits`, the commits an update brings are `new ^old`: when a ref
is created, every commit reachable from its new tip. A tag that resolves to a
blob or tree brings no commits and satisfies this requirement. Only a NIP-GS commit
signature satisfies it; an OpenPGP, SSH or X.509 signature does not, and a
NIP-GS owner attestation neither satisfies nor alters it. It proves each
commit is intact under some key, not that the key belongs to a member. A relay
that cannot list or read every such commit MUST refuse the update. A relay
MAY bound how many commits it reads per update. Under this rule, the relay
MUST refuse a new matching ref if its tip reaches any unsigned commit.
Unsigned history unreachable from that tip does not affect the new ref.

A verified signer is the author of what it signed. Wherever approvals must be
independent, an approval by a signer of a commit the update brings, or by an
owner the relay has recorded for that signer, does not count. A relay that
cannot list or read every such commit counts no approval for that update.

## Governance state (`kind:39010`)

The relay signs the accepted document's exact content bytes as the new head.

```jsonc
{
  "kind": 39010,
  "pubkey": "<relay>",
  "created_at": <later than the previous head>,
  "tags": [
    ["community", "<community UUID>"],
    ["d", "<document address>"],
    ["prev", "<the command's prev>"],
    ["command", "<event ID of the 9060>"],
    ["revision", "<previous revision + 1, starting at 1>"],
    ["a", "<repository coordinate>"],   // repository documents only
    ["h", "<bound channel UUID>"]       // repository documents only
  ],
  "content": "<the command's content, byte for byte>"
}
```

A client reads the current head with the HTTP bridge (`POST /query`,
NIP-98):

```jsonc
// request
[{"governance_head":1,"document":"<document address>"}]
// response
{"governance_head":1,"community_id":"<UUID>","document":"<address>","head":<39010 event>|null}
```

The filter MUST be exactly this one object. `head: null` is an authenticated
statement that the document does not exist. A client MUST verify the head's
signature, kind, and its single `d` and `community` tags, and MUST parse
`content` as the document for that address before showing it or using it as
`prev`. A floor or trusted-checks head is readable by any admitted key with
a place in the community. A repository document's head is readable by anyone
who may read the repository, and for a governed repository the relay records
that read in the audit log.

## Git evidence (`kind:9061`)

A signed statement about one exact change: an approval, or a check result.

```jsonc
{
  "kind": 9061,
  "pubkey": "<reviewer or check producer>",
  "created_at": 1769990000,
  "tags": [
    ["community", "<community UUID>"],
    ["a", "<repository coordinate>"],
    ["ref", "refs/heads/main"],
    ["head", "<candidate commit ID>"],
    ["base", "<target commit the signer saw>"]
  ],
  "content": "{\"version\":1,\"body\":{\"type\":\"approval\",\"approved\":true}}"
}
```

`ref` is an exact ref, with no `*`. `head` and `base` are commit IDs of the
same length, 40 or 64 lowercase hex. An approval is version 1:

- `{"type":"approval","approved":true|false}`. `false` withdraws this
  signer's approval of the subject.

A version 2 check result names one run of the check:

- `{"type":"check_run","name":"<check>","run":N,"status":"pending|passed|failed"}`.
  `run` is the producer's own sequence for this check and subject, 1 to
  2^53−1; a higher run supersedes a lower one. A terminal status is final
  for its run.

A version 2 event also carries `["context","commit|target|merge"]`, and
exactly in `merge` context `["merge","<merge commit ID>"]`, with the same
length as `head`. A check result's `head` and `merge` are never all zeros;
`base` is all zeros when the update creates the ref. The context says which fields the result binds, and only
those are judged when the change lands:

| Context | Binds | Signed provenance only |
|---------|-------|------------------------|
| `commit` | `head` | `ref`, `base` |
| `target` | `head`, `ref`, `base` | |
| `merge` | `merge`, `ref`, `base` | `head` |

A version 1 `check` body (`{"type":"check","name":...,"passed":...}`) is
also accepted during the transition. The relay reads each as a
`commit` result in a run of its own, ordered by when it was accepted and
older than any version 2 run.

Evidence carries no claim about the signer's role or trust. The relay
decides when the change lands. An approval counts only from an eligible
human reviewer, and only while it is the signer's newest statement for the
same ref, head and base. For check results, the relay keeps one current run
per producer, check and bound subject: the highest it has accepted, never
the newest to arrive. A run passed when it has a `passed` statement. A
`check` requirement's producers are the keys the current `trusted` document
lists for the name, narrowed to `producer` when the rule names one. It is
met when some producer's current run passed and no producer's current run is
pending or failed. With a `producer`, no other key can satisfy or block it.
A requirement with no producer is unmet.

The relay accepts a lower run's statements as history; they never count. A
statement that repeats a run's status, or a `pending` after its terminal
status, is accepted and changes nothing. A terminal status that contradicts
the run's is refused. The signer must be able to read the repository.
Accepted evidence is private audit data and is never served as an event.

## Git grant command (`kind:9062`)

An agent's owner grants it Git access, stored by the relay, so revoking it
takes effect on the agent's next request.

```jsonc
{
  "kind": 9062,
  "pubkey": "<owner>",
  "created_at": 1769990000,
  "tags": [
    ["community", "<community UUID>"],
    ["repo", "<repository coordinate>" | "*"]
  ],
  "content": "{\"version\":1,\"op\":\"grant\",\"agent\":\"<agent key>\",\"level\":\"push\",\"expires_at\":1770000000}"
}
```

`repo` is one repository, or `*` for every repository in the community.

| `op` | Fields | Meaning |
|------|--------|---------|
| `grant` | `agent`, `level`, optional `expires_at` | Grant `agent` up to `level` until `expires_at` (Unix seconds, 1 to 2^32-1) |
| `revoke` | `grant` | Revoke the grant this command event ID created |

`level` is `read`, `push` or `manage`, lowest first, and each includes those
below it.

- **Grant**: the signer MUST be the agent's recorded NIP-OA owner, MUST NOT
  be the agent, and MUST be admitted to the community and not itself an
  agent. For one repository, the signer's channel role must cover `level`,
  and if `floor` sets a delegation ceiling for the repository's effective
  labels below `level`, the relay MUST reject the grant. Wildcard (`*`)
  grants are not checked against label caps at admission and are capped per
  repository at use. `guest` and above covers `read`, `member` and `bot`
  cover `push`, and `owner` and `admin` cover `manage`. Under a floor,
  `expires_at` is required and must fall within `max_grant_seconds`. A grant
  already expired is rejected.
- **Revoke**: the issuer may always revoke its own grant. Otherwise the
  signer must not be an agent, and must be an admin of the repository's
  channel or, for `*`, a community admin. `repo` must match the grant's scope, and a grant is
  revoked once.

A grant is a ceiling. At each use the relay caps it by the owner's current
role in the repository's channel and by the repository's current floor
delegation ceiling, and re-reads the floor's lifetime cap, so a role change,
a ban, a label change or a tighter cap takes effect without a revoke. Direct
channel membership is unaffected by delegation caps. Live grants for a
repository can be listed through the bridge:

```jsonc
// request
[{"git_grants":1,"repo":"<repository coordinate>"}]
// response
{"git_grants":1,"community_id":"<UUID>","repo":"<coordinate>","grants":[
  {"id":"<grant event ID>","scope":"<coordinate>|*","owner":"<key>","agent":"<key>",
   "level":"push","expires_at":"<RFC 3339>"|null,"created_at":"<RFC 3339>"}],
 "truncated":false}
```

`grants` is newest first and holds at most 200 entries. `truncated` is
`true` when more live grants are visible to the reader than were returned. A
client MUST NOT present a truncated list as complete, for example as proof
that an agent holds no grant.

## Relay behavior

A relay that implements this NIP:

- MUST apply each command atomically with its audit entry. If the entry
  cannot be written, nothing changes and the client gets an error.
- MUST answer `OK true` for an accepted event, or for a resubmission of an
  event already accepted, and `OK false` with a reason otherwise. Live
  resubmissions are also subject to the 15-minute clock limit above. A
  `conflict:` reason means `prev` no longer names the head: read it again.
- MUST NOT return a `9060`, `9061` or `9062` from any read, or deliver one
  live.
- MUST reject a `39010` from a client.

A relay that does not implement this NIP will likely store these kinds as
ordinary events that any reader can query, and so expose who approved what
and which agents hold grants. Until this draft has an upstream number, it is
not listed in NIP-11 `supported_nips`. A client SHOULD publish these kinds
only to a relay that answers `governance_head` queries.

## Security

- **Signatures bind scope.** `community`, the document address, the
  repository and the commit subject are all signed, so an event cannot be
  replayed into another community, repository, ref or commit. The 120-second
  window and replay-by-ID bound reuse in time.
- **Strict parsing.** Duplicate keys, unknown fields and unknown variants are
  rejected, so two parsers can never disagree about a document's meaning.
- **No self-asserted standing.** Evidence states only what was approved or
  checked. Whether it counts is decided from relay state when the change
  lands.
- **Revocation is immediate.** Grants are relay state, not bearer tokens
  that agents carry. Nothing an agent holds keeps working once a grant is
  revoked, expires, or exceeds the owner's current role.
- **Privacy.** Commands and evidence are visible only through audit reads.
  Heads and grant lists are shown only to readers of the repository, or of
  the community for its own documents.
