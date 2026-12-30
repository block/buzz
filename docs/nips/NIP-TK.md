NIP-TK
======

Tasks
-----

`draft` `optional` `relay`

**Depends on**: [NIP-AR](NIP-AR.md) (channel artifacts), [NIP-CL](NIP-CL.md) (system channels), NIP-29 (relay-based groups)

This NIP defines `kind:45012`, a **task revision**. A task is a small, shared record for one unit of work. It has a title, a status, people, an optional parent, an optional place for its discussion, references to things outside the task, and one extension block for each plugin that adds data to it. The core has no workflow state. Plugins keep their workflow in their extension blocks or in their own records. So different plugins, and clients with no plugin, can read and edit the same task.

A task is a NIP-AR artifact with its own kind. It uses the NIP-AR envelope, identity, revisions, access, moves, deletion, moderation, queries and sync. This NIP states only where tasks differ:

- The relay validates each task revision when it accepts it (see [Validation](#validation)). A reader can rely on the structure of a task that a conforming relay returns.
- The relay serves [title search](#title-search) for this kind only.
- A NIP-AR read of tasks without `#h` also reads the [system channels](#system-channels) that the reader is a member of. This changes the NIP-CL rule for these reads only.

## Event format

Each revision carries a complete snapshot (standard signing fields omitted):

```jsonc
{
  "kind": 45012,
  "pubkey": "<writer>",
  "tags": [
    ["ar", "1"],
    ["d", "04737c81-e5e8-4412-bb47-f446813cfeba"],
    ["h", "9b353519-f4fe-4757-aef4-bec6cc0ae54c"],
    ["type", "buzz.task"],
    ["title", "Fix the payment timeout"],
    ["op", "update"],
    ["prev", "<previous revision id>"],
    ["root", "<source thread root event id>"],
    ["channel", "c1f0a6d2-7e34-4b19-8a55-3d9e2b6f0a71"],
    ["status", "active"],
    ["parent", "8d2f6c1a-3b0e-4c55-9a7d-2f1e6b4c9d10"],
    ["p", "<pubkey of the owner>"],
    ["p", "<pubkey of the assignee>"],
    ["ref", "github:pr:example-org/example-repo#42"],
    ["ref", "linear:issue:ENG-123"],
    ["ext", "kanban"]
  ],
  "content": "<the JSON object below, encoded as a string>"
}
```

Decoded `content`:

```json
{
  "version": 1,
  "title": "Fix the payment timeout",
  "status": "active",
  "source": "<source thread root event id>",
  "channel": "c1f0a6d2-7e34-4b19-8a55-3d9e2b6f0a71",
  "parent": "8d2f6c1a-3b0e-4c55-9a7d-2f1e6b4c9d10",
  "people": [
    {"pubkey": "<pubkey of the owner>", "role": "owner"},
    {"pubkey": "<pubkey of the assignee>", "role": "assignee"}
  ],
  "refs": [
    {
      "key": "github:pr:example-org/example-repo#42",
      "url": "https://github.com/example-org/example-repo/pull/42",
      "title": "Retry the payment call once"
    },
    {"key": "linear:issue:ENG-123", "url": "https://linear.app/example-org/issue/ENG-123"}
  ],
  "ext": {
    "kanban": {"version": 1, "column": "Doing", "order": 3}
  },
  "createdBy": "<pubkey of the creator>",
  "createdAt": 1796919900,
  "updatedAt": 1796920400
}
```

### Envelope

The NIP-AR envelope tags (`ar`, `d`, `h`, `type`, `title`, `op`, `root`, `prev`) keep their NIP-AR meaning and rules, with these differences:

- `type` MUST be `buzz.task`. The relay rejects a kind-45012 revision with another type. The kind, not the type, makes a record a task: a kind-45010 artifact of type `buzz.task`, such as one from before this NIP, stays an ordinary NIP-AR artifact. Readers select tasks with `kinds: [45012]`.
- Tasks and kind-45010 artifacts share one identity space. A `d` names at most one record in a community, of either kind. A `create` whose `d` is in use by either kind fails, with the NIP-AR disclosure rule.
- Every revision of a `d` has the kind of its current revision. The relay rejects a revision of the other kind. So a kind-45010 artifact never becomes a task, and a task never becomes a kind-45010 artifact. A head or history read of a task names `kinds: [45012]`; the same read without `kinds` reads kind 45010 and returns nothing for a task.
- A move removes the task from its source with the NIP-AR kind-45011 removal. This NIP adds no removal kind. A removal names the `d`, and the `d` is unique across both kinds, so a client applies it by `d` with no kind.

## Content

`content` is a UTF-8 JSON object.

| Field | Required | Meaning |
| --- | --- | --- |
| `version` | yes | Content format version. This NIP defines `1`. |
| `title` | yes | One-line title. The only text field in the core. |
| `status` | yes | `open`, `active`, `done` or `canceled` (see Status). |
| `source` | no | Event ID of a thread root in the home channel, normally the thread where the task started. |
| `channel` | no | ID of the channel where the task is discussed (see Discussion). It MUST NOT be the home channel. |
| `parent` | no | `d` of the parent task. The parent MAY be in another channel. A task MUST NOT name itself. |
| `people` | no | People and agents on the task. Each entry is `{"pubkey": <hex>, "role": <string>}`; `role` is optional. Absent means empty. |
| `refs` | no | References (see References). Absent means empty. |
| `ext` | no | One object for each plugin, keyed by plugin ID (see Extensions). Absent means empty. |
| `createdBy` | yes | Pubkey of the creator, as the creating writer states it. |
| `createdAt` | yes | Creation time, Unix seconds. |
| `updatedAt` | yes | Time of this revision, Unix seconds. |

Pubkeys and event IDs are 64 lowercase hex characters. UUIDs follow NIP-AR. Times are non-negative integers, written with no fraction or exponent. An object in `content` MUST NOT have the same key twice.

Unknown fields, at the top level or inside entries of `people` and `refs`, are allowed. Editors keep them, as NIP-AR requires.

### Tags

This NIP adds filter tags to the envelope. Each filter tag has exactly two string elements.

| Tag | Occurs | Value |
| --- | --- | --- |
| `title` | once | Equal to `content.title`. |
| `root` | at most once | Equal to `content.source`; absent when it is absent. |
| `channel` | at most once | Equal to `content.channel`; absent when it is absent. |
| `status` | once | Equal to `content.status`. |
| `parent` | at most once | Equal to `content.parent`; absent when it is absent. |
| `p` | once for each entry of `people` | The entry's `pubkey`. The role is only in `content`. |
| `ref` | once for each entry of `refs` | The entry's `key`. |
| `ext` | once for each key of `ext` | The plugin ID. |

`content` is the source of each value. A writer writes the filter tags from `content`. For `p`, `ref` and `ext`, the set of tag values MUST equal the set of values in `content`; order does not matter.

The tag names `channel`, `status`, `parent`, `p`, `ref` and `ext` are reserved for the meanings above. Other tags are annotations. Editors keep them, as NIP-AR requires, except the NIP-AR `preview` annotation, which follows its own update rule. Tags that a signer sets for itself, such as NIP-OA `auth`, are not annotations: an editor never copies them from another revision.

### Status

| Value | Meaning |
| --- | --- |
| `open` | Not started. |
| `active` | Work is in progress. |
| `done` | Finished. |
| `canceled` | Will not be done. |

Any writer MAY set any status. This NIP defines no transitions. A plugin that needs finer states keeps them in its extension block. A new status value needs a new `version`. Completing or canceling a task is a status change, not a NIP-AR deletion. Use deletion only for a task that was created in error.

### Discussion

A task names where people discuss it with two optional fields. They do not depend on each other.

| `channel` | `source` | Where the task is discussed |
| --- | --- | --- |
| set | set or absent | The discussion channel. `source` is only a link to a thread, normally the one where the task started. |
| absent | set | The source thread. |
| absent | absent | The home channel as a whole. |

- **`source`** is a thread root in the home channel, normally the thread where the task started. A task has one source thread at most. After a move, a writer removes it or sets it to a thread in the new home channel (see [Access](#access)).
- **`channel`** is a channel of its own for the task: a normal channel, or a NIP-CL system channel that no chat list shows. It has its own members. It can hold many threads, and it stays with the task when the task moves to another home channel. A move into the discussion channel removes `channel` (see [Access](#access)).
- **`channel` is a pointer and gives no access.** The home channel alone decides who reads and writes the task (see [Access](#access)). The discussion channel decides who reads and writes the discussion. So a person can see a task and not be in its discussion. Such a person joins the discussion channel under that channel's own rules, and is not a member before that. A reader that cannot read `channel` treats it as an unavailable reference, as for `parent`.
- **Visibility.** When the home channel is not open, the discussion channel MUST NOT be open. An unlisted open channel counts as open. A writer that sets `channel`, or moves a task that has one, MUST keep this rule.
- A writer MAY set, change or remove `channel` in any revision. The relay does not create, archive or delete a channel for a task. Two tasks MAY name the same discussion channel.

### Limits

- The UTF-8 byte length of the event's `content` string is at most 32,768. This is lower than the relay's general event content limit, so that a task stays small to sync and to show in lists. The signed event also fits within the NIP-AR tag limits.
- `title` follows the NIP-AR title rule (nonblank, at most 512 UTF-8 bytes) and has no line break.
- Each `pubkey` occurs at most once in `people`. A `role` is 1 to 128 UTF-8 bytes.
- Each `key` occurs at most once in `refs`. A `key` is 1 to 1,024 UTF-8 bytes, a `url` at most 2,048 bytes and a `title` 1 to 512 bytes. A `url` is an absolute `http` or `https` URL.
- Each extension block is at most 8,192 bytes (see Extensions).

A writer checks these limits before it signs and rejects an edit that exceeds them. It MUST NOT truncate.

## Validation

The relay MUST validate each kind-45012 revision before it accepts it, after the NIP-AR envelope checks. A deletion has empty content, as NIP-AR defines, and only the envelope checks apply to it. For every other `op`, the relay rejects the revision when:

1. `content` is not a JSON object, an object in it has the same key twice, a required field is missing, or a field has the wrong JSON type or format.
2. `version` is not a version that the relay supports.
3. `status` is not one of the values of its `version`.
4. A filter tag does not match its field, a filter tag occurs more often than the tag table allows, or `type` is not `buzz.task`.
5. A limit is exceeded, a `pubkey` repeats in `people`, or a `key` repeats in `refs`.
6. A plugin ID breaks the ID rule, or an extension block is not a JSON object or exceeds its budget.
7. `parent` equals `d`.
8. `channel` equals the home channel.
9. The revision is a `create`, or its `channel` differs from the `channel` of the current head, and the author cannot post a kind-9 message in the named channel. A value that names no channel of the community counts as a channel that the author cannot post in.
10. The revision is a `create` or a `move`, or its `channel` differs from the `channel` of the current head, and the named channel is open while the home channel of the revision is not open.

Rules 9 and 10 apply only when the revision sets or changes `channel`, and rule 10 also when it moves the task. They use the state of the channels when the relay accepts the revision. Any other revision keeps its `channel` with no check, so a later change to a channel, such as its deletion or a new visibility, never blocks an edit of the task, and an author who is not a member of the discussion channel can edit the other fields. A missing channel and a channel that the author cannot post in fail the same rule with the same reason, so the check discloses no channel. A reader handles a `channel` that no longer exists as an unavailable reference.

The relay rejects with a NIP-01 `OK` false message whose reason starts with `invalid: task:` and names the first rule that failed, for example `invalid: task: status tag does not match content`. It accepts or rejects the whole revision. It never stores part of a revision or repairs it.

The relay checks only the revision itself, the NIP-AR head state and, for `channel`, the two channels. Except for the `channel` comparison of rules 9 and 10, it does not compare `content` with earlier revisions. It does not check that a `parent`, a `p` pubkey or a referenced thing exists or can be read: such a check would disclose records that the writer cannot read. `createdBy` and `createdAt` are what the writer states.

A reader that gets a task from a relay that does not advertise task validation (see [Relay information document](#relay-information-document)) handles a deletion as NIP-AR defines, and applies rules 1 to 8, which need only the revision, to every other revision. It does not apply rules 9 and 10: they depend on the author's membership and the channels' visibility when the relay accepted the revision, and a reader cannot know that state later. When a revision breaks rules 1 to 8, or has a `version` that the reader does not support, the reader shows the NIP-AR safe fallback (title, type and home link) and does not edit the task. A reader MUST handle a `parent` that it cannot read, that does not exist or that makes a cycle, as NIP-AR requires for references.

### Identity

A new task uses a random UUID as `d`. A client MAY use the NIP-AR standard derivation instead, with type `buzz.task`, for example to make one task for one message, or to migrate a record (see Migration). The NIP-AR ensure flow applies, with `kinds: [45012]` on its head read.

## People

`people` lists the people and agents on the task. A `role` is a free-text label, such as `owner`, `assignee` or `reviewer`. It is information only. A person in `people` gets no access and no permission from the entry, and a person who is not in `people` loses none.

## References

A reference links the task to something outside it: a pull request, a ticket, a document, a message or another record. The core does not know these kinds. It stores a key, indexes it, and shows the optional link and label.

| Field | Required | Meaning |
| --- | --- | --- |
| `key` | yes | An opaque string `<system>:<kind>:<id>`, or `url:<absolute URL>`. It is the `ref` tag value and the search value. |
| `url` | no | A link that a client can open with no plugin. |
| `title` | no | A display label. |

A relay query matches a `ref` value exactly. So clients that link the same thing MUST write the same key. The common prefixes below fix the key form for some systems:

| Prefix | Key form | Example |
| --- | --- | --- |
| `github:pr` | `github:pr:<owner>/<repo>#<number>`, owner and repo in lowercase | `github:pr:example-org/example-repo#42` |
| `github:issue` | `github:issue:<owner>/<repo>#<number>`, owner and repo in lowercase | `github:issue:example-org/example-repo#7` |
| `linear:issue` | `linear:issue:<identifier>`, identifier in uppercase | `linear:issue:ENG-123` |
| `buzz:message` | `buzz:message:<event id>`, the 64 hex characters in lowercase | `buzz:message:5f0c…e1a2` (shortened here) |
| `buzz:task` | `buzz:task:<d>`, the `d` as the task has it | `buzz:task:0b9f6a3e-6f0a-4c1d-9a55-2f7f4f1f3c10` |
| `url` | `url:<absolute URL>`, scheme and host in lowercase, no fragment, the rest as written | `url:https://example.org/design` |

`github` means `github.com`. A `buzz` key names a message or a task in the same community. For a message, `url` MAY be the relay's web link, `https://<relay host>/open/message?channel=<channel id>&id=<event id>`. A `buzz:task` reference is a link only: it does not replace `parent`, and it gives no access to the other task. A `url` key matches only the same written URL, so use a system prefix when one exists. A client MAY use any other prefix with no change to this NIP. A new prefix SHOULD name the system first and keep each part in one fixed form, so that independent clients write the same key. The relay does not check key forms; a key is any string within the limits.

A reference holds no live state of the linked thing, such as review, CI or ticket state. A plugin keeps that state in its own record. A reference does not give access to the linked thing; that service keeps its own access rules.

## Extensions

A plugin that needs more than the core adds one block under `ext.<pluginId>`:

- **Owned by the plugin.** The block is a JSON object in any shape that the plugin chooses. The relay, the host and other plugins do not interpret it. The block SHOULD carry its own `version`.
- **Kept by every writer.** A writer MUST keep every block that it does not own, as the same JSON value. A client with no plugin, or with other plugins, can edit the task and lose nothing.
- **Plugin ID.** The key is 1 to 64 bytes of lowercase ASCII letters, digits, `_`, `-` and `.`, and starts with a letter, for example `kanban` or `example.kanban`. This NIP keeps no registry. A publisher SHOULD choose an ID that other plugins are unlikely to use.
- **Size budget.** One block is at most 8,192 bytes, measured as the UTF-8 byte length of the block serialized with the JSON Canonicalization Scheme (RFC 8785). The measure does not depend on how a writer formats `content`, so a writer that keeps another plugin's block cannot push it over the budget. All blocks also share the 32,768-byte limit of `content`.
- **Large data elsewhere.** A plugin keeps large or fast-changing data, such as a plan or a checklist, in its own artifact type, with a tag that names the task's `d`, for example `["task", "<d>"]`. It SHOULD put that artifact in the task's home channel, so that both records have the same audience.

## Access

Access follows NIP-AR: a task has the access of its home channel, and it has no access rules of its own.

- A person who cannot read the home channel does not get the task in any read, list, count or search.
- A person who can post a kind-9 message in the home channel can create, edit, delete and restore its tasks. A move needs write access in both channels, and it changes the task's audience. NIP-AR rejects a move whose `root` is not an anchor in the destination, so a move removes `source` and `root` or sets them to an anchor in the destination. A move revision is a complete snapshot, so a writer MAY also change or remove `channel` in it. A move into the discussion channel itself MUST remove `channel` in the same revision, because `channel` cannot equal the home channel; the discussion then stays in that channel, which is now the home channel. Any other move leaves `channel` as it is, so the discussion follows the task; the visibility rule of [Discussion](#discussion) applies to the destination, and the relay checks it on the move.

Each plugin owns the checks for its own actions. For example, a plugin decides whether any member can steer its agent in a task, or only the agent's owner can. The task record grants no permission for those actions.

## Editing and history

Any writer of the home channel MAY edit any field of any task in it. Edits follow the NIP-AR `prev` rule: two competing edits cannot both succeed. On a conflict, the writer reads the current head, applies its change again to that head, and sends a new revision. It MUST NOT resubmit with only `prev` replaced. A writer sets `updatedAt` on each revision.

The NIP-AR revision chain is the task's history. Each revision is a signed, complete snapshot, so a reader can see who changed what.

A task field is not a trusted approval. Any writer of the home channel can set any field, and `createdBy` is only what the creating writer stated. A consumer that needs to know who did something checks the signer of the revision, or keeps the approval in its own record. The signer of the `op=create` revision is the creator, except for a migrated task, which the migrating device signs.

## Queries

Readers find tasks with the NIP-AR current-state, head, history, summary and incremental reads and with sync, with `"kinds": [45012]`. A filter selects one kind: a filter whose `kinds` has both 45010 and 45012 fails. A filter with no `kinds` reads kind 45010, as before this NIP. Values match exactly; there is no prefix match.

Which task has this ticket:

```json
[{"artifact": "current", "kinds": [45012], "#ref": ["linear:issue:ENG-123"]}]
```

Open work that I am on:

```json
[{"artifact": "current", "kinds": [45012], "#p": ["<my pubkey>"], "#status": ["open", "active"]}]
```

Child tasks of a task:

```json
[{"artifact": "current", "kinds": [45012], "#parent": ["04737c81-e5e8-4412-bb47-f446813cfeba"]}]
```

A live set of the open tasks in one channel that a plugin has data on:

```json
["REQ", "kanban-tasks", {"artifact": "current", "kinds": [45012], "#h": ["9b353519-f4fe-4757-aef4-bec6cc0ae54c"], "#ext": ["kanban"], "#status": ["open", "active"]}]
```

Done and canceled tasks stay current until someone deletes them, and a sync fails above the relay's `max_events`. So a live set SHOULD select open work with `#status`, and read finished work with paged queries.

Open tasks whose title has the word "payment" and a word that starts with "time":

```json
[{"artifact": "current", "kinds": [45012], "#status": ["open", "active"], "search": "payment time"}]
```

A plain NIP-01 read of kind 45012, without `artifact`, returns only the current revision of each task, including a deletion, unless it names revisions by `ids`. The relay already reads kind 45010 in this way.

## Title search

People find work by its title. A NIP-01 tag match cannot do this: it compares whole values. Relay full-text search (NIP-50), where it indexes a kind, reads the whole `content` of each event, so for a task it would also match words in pubkeys, references and extension blocks. So a task query has a title search. A filter without `artifact` keeps the NIP-50 meaning of `search`.

**Request.** An HTTP current-state task query (`POST /query` with `"artifact": "current"` and `"kinds": [45012]`, or the wrapped `query` of a NIP-AR summary read) MAY have a `search` field. Its value is a string of 1 to 512 UTF-8 bytes with no NUL byte. `/count` accepts the same field on a current-state task query. Other views (`history`, `head`), sync `REQ` filters, incremental reads and kind-45010 queries reject `search`.

**Match.** The relay matches `search` against the title of each current task head, and against nothing else: not other fields, other tags or earlier revisions. It splits the search text and the title into words and folds case in the same way as the relay's message search (Postgres `simple` text-search configuration). A title matches when it has every word of the search text. The last word also matches a word that starts with it, when the last word has at least 3 characters; a shorter last word matches only a whole word. A search text with no word matches nothing.

**Scope and order.** `search` combines with every `#name` predicate with AND. The relay applies access, channel scope and tag predicates before pagination, as for every current-state query. Deleted and retired heads never match. Results keep the order and the pages of the same query without `search`.

**Bounds.** The relay MUST serve `search` from an index of current task titles, not by a scan of event bodies, within the query execution budget. A request that the relay cannot finish within its limits fails explicitly; it never returns a partial page as complete.

## System channels

A plugin MAY use a NIP-CL system channel as a task's home channel, for example for tasks that only its members read and that no chat list shows. The rules of this NIP apply there unchanged.

**Reads.** NIP-CL leaves system channels out of every read that does not name them, so that clients that do not know system channels stay correct. No client from before this NIP reads kind 45012, so that reason does not apply to tasks. This NIP therefore changes the NIP-CL rule for the NIP-AR reads of kind 45012 (current-state, head, history, title search, count, summary and incremental). These reads have this scope:

- With `#h`: the named channels that the reader can read, of any type, as in NIP-AR. Sync always has `#h`.
- Without `#h`: the NIP-AR scope (the legacy channel types that the reader can read), plus the system channels that the reader is a member of.

An open system channel that the reader is not a member of stays named-only, as an unlisted open channel does in NIP-CL, so that a read across channels stays bounded by the reader's own channels. A channel type added after NIP-CL `system`, such as `group`, stays named-only until a NIP defines its task scope. Kind-45010 reads, plain NIP-01 reads of kind 45012 (without `artifact`) and NIP-50 search keep the NIP-CL rule unchanged. A client that does not show system channels drops their tasks from its views, by the channel type in the channel's kind-39000 metadata.

**Writes.** A member with a writing role (`owner`, `admin`, `member` or `bot`) creates and edits tasks, as for any channel. A `guest` reads only.

**Discussion.** `source` MUST be a thread root in the system channel. Clients that do not support system channels do not show that channel, so they do not show the source thread either. A task in any channel MAY name a system channel as `channel`; the rules of [Discussion](#discussion) apply.

**Links across channels.** A task in another channel MAY name a task in a system channel as `parent`. A reader that cannot read the parent treats it as an unavailable reference.

## Relay information document

A relay that supports this NIP adds a `tasks` object to the NIP-11 `artifacts` object:

```json
"tasks": {"version": 1, "kind": 45012, "content_versions": [1], "max_content_bytes": 32768, "max_ext_block_bytes": 8192, "title_search": true, "system_channel_scope": true}
```

The relay advertises `tasks` only when every backend that can serve the connection runs all of this NIP: validation, title search and the system channel scope. A relay without `tasks` rejects kind 45012 as an unsupported kind.

## Relay work

This section is informative. It lists what a relay that already runs NIP-AR builds for this NIP. Tasks reuse the NIP-AR write path, the `artifact_heads` and `artifact_revisions` tables, the current-state, head, history, summary, incremental and sync reads, the kind-45011 removal and the moderation rules. The work is to let that machinery accept a second revision kind, and to add what is new.

**Kind and ingest**

- Register kind 45012 as a stored, channel-scoped kind that needs the `messages:write` scope, as kind 45010 does. Send it to the NIP-AR accept path, including the duplicate-revision shortcut.
- Let the envelope check accept both revision kinds, and require `type` `buzz.task` on kind 45012.
- In the head compare-and-set, after the NIP-AR home and `prev` checks, reject a revision whose kind differs from the kind of the current head event. The tables need no kind column: the head row names the head event, and the event has its kind.
- After the envelope check, run the task validator of [Validation](#validation) on kind 45012. Rules 1 to 7 read only the event. Rules 9 and 10 read the `channel` tag of the current head. Only for a `create`, a `move` or a changed `channel` do they also read the visibility of the home channel and of the named channel and the author's membership in the named channel, in the transaction that advances the head. Every other revision needs none of these reads. The validator needs a JSON parser that reports duplicate keys and an RFC 8785 serializer for the extension budget, and it returns the `invalid: task:` reason.

**Reads**

Several read paths fix kind 45010 today, or carry no kind because only one revision kind exists. Each one takes the kind from the filter:

- The artifact query parser, which accepts only `kinds: [45010]`, and the router that sends a filter with an artifact kind to the artifact reads. A filter with kind 45012 MUST reach the artifact reads, so that the relay never drops a predicate that the generic path does not support. Reject a filter that has both kinds. A filter without `kinds` keeps kind 45010.
- The shared current-state scope predicate, and the reads built on it: head lookup, history, summaries, sync snapshot pages and the live head re-read of a sync.
- The incremental reads' candidate query, which has its own copy of the access rule and no kind today. It selects candidates by the kind of the head event, so that a kind-45010 incremental read gets no rows for tasks.
- The plain NIP-01 read filter that returns only current heads, and the `#d` match that runs before the page limit for artifact kinds. Both list kind 45010 only.
- The kinds that wake live syncs. A kind missing there stops live sync updates with no error.

Add the task system channel scope of [System channels](#system-channels) to the scope predicate and the incremental candidate query for kind 45012 only: a system channel where the reader's membership is active.

**Title search**

- Add a nullable `title` column to `artifact_heads`. The accept path writes the title of each kind-45012 head in the same statement that advances the head, and NULL for a deletion and for kind 45010.
- Add a GIN index on `to_tsvector('simple', title)` for the rows where `title` is not NULL. It needs no trigger, function or data backfill: no kind-45012 head exists before the release, and the accept path fills the column from the first one.
- When a redaction retires a task head, set its `title` to NULL in the same transaction, so that no copy of a redacted title stays in the index. The read also joins the head event, as every current-state read does, so a retired head never matches.
- Parse `search` only on current-state task queries, summaries and counts. Build the text-search query from the words of the text, with a prefix match on a last word of 3 or more characters and a whole-word match on a shorter one. The relay's message search treats a short last word in another way, so this needs its own builder. Do not pass user text as text-search syntax.

**Deletion and moderation**

- Add kind 45012 to the kinds that a NIP-09 kind-5 request and an operator delete cannot remove, and classify it for account deletion as kind 45010 is classified. NIP-29 redaction and retirement need no other change than the title clear above.
- Keep the NIP-50 message search rule for kind 45010 (current heads only) for kind 45012 too, where the relay indexes the kind.

**Tests**

Add tests for each read path above with kind 45012, and for a kind-45010 read that must not return a task. Existing tests that use `buzz.task` as a kind-45010 type stay valid, because this NIP does not reserve that type on kind 45010.

**Advertisement**

- Add the `tasks` object to NIP-11 after all of the above runs on every backend. Keep `revision_kind` 45010 unchanged, so that clients that read it see no change.

**Not changed**

The kind-45011 removal, the NIP-AR state rules of the compare-and-set, the root anchor rule, and the moderation and channel lifecycle rules apply to tasks with no change.

## Host interface for plugins

A host that gives tasks to plugins exposes:

- Reads and writes of kind-45012 revisions through its NIP-AR reader and writer, with the `prev` conflict result and the `invalid: task:` reason passed through unchanged.
- With each task, the viewer's access in the home channel: whether the viewer can write, and the viewer's channel role (for example `owner`, `admin`, `member`, `guest` or `bot`), or none for a nonmember of an open channel. The host uses the roles that it already has. This value is not stored in the task.
- With each task that has `channel`, whether the viewer can read that channel and whether the viewer is a member of it. This value is not stored in the task.
- Title search and the task queries of this NIP, with the relay's errors passed through.

## Not in this NIP

| Not included | Where it goes |
| --- | --- |
| Workflow state: stages, review gates, who has the next step | The plugin's extension block or its own records. |
| A plan or checklist | The plugin's own artifact type, with a tag that names the task's `d`. |
| Live state of linked things: CI, review, ticket state | The plugin's own record or cache. |
| Agent runtime state: sessions, models, folders, machines | The device or the plugin. |
| Per-person view state: pins, snooze, read marks | Private to the person. |
| A description or summary | The discussion, or a plugin's extension block. |
| A rule that lets a member of a private home channel join the private discussion channel alone | A later NIP. Until then, a member of the discussion channel adds the person. |
| A discussion room with no members of its own, whose readers are the readers of the home channel | A later NIP. It needs channel access that one channel takes from another. `channel` can name such a room with no change to the task. |
| A read-only copy of the discussion in the home channel, or of home channel messages in the discussion | A later NIP, or a plugin. |
| Client behaviour for the discussion: when to join, notices, how to show a task whose discussion the viewer is not in | Each client. |
| Per-task permissions | The home channel's access, then each plugin's checks. |
| Client UX, such as notices when a person is added or how to show many child tasks | Each client. |

## Migration

A plugin that already stores tasks as kind-45010 artifacts of its own type moves to kind 45012 as follows. NIP-AR does not let a kind or a type change, so each existing record gets a new task with a new `d`.

1. **Read both.** Ship a plugin version that reads both records. When both exist for one task, it reads and edits only the kind-45012 task. Start step 2 only when every supported plugin version does this, or an older version keeps editing the old record after the copy.
2. **Create one task for each old record.** The plugin creates a kind-45012 task in the same home channel. It derives `d` with the NIP-AR standard derivation, with `type` `buzz.task` and `key` set to the old record's `d`. So two devices that migrate the same record make one task. The derivation uses the old record's home channel when the plugin reads it, so a record that moves during the copy can get one task in each home; the plugin then keeps the task in the old record's current home and deletes the other. A client can already have edited that other copy. So before the deletion the plugin reads the copy's head, applies its edits to the task that it keeps, and sends the deletion with that head as `prev`. On a conflict it does the same again with the new head. Migration only creates: when that `d` already exists, live or deleted, the plugin does nothing, so it never overwrites a later edit or restores a task that a person deleted. The plugin keeps the old record's creator in `createdBy`. It maps the core fields (a link to the thread where the task started becomes `source`), puts the rest of its data in `ext.<pluginId>` (including the old `d` and the ID of the old revision that it copied) or in its own artifacts, and points those artifacts to the new `d`. When the relay rejects a mapped revision, the plugin keeps the old record, reports the reason and retries after a fix; it does not drop fields to pass validation.
3. **Write the new record only.** After the copy, the plugin writes changes only to the task.
4. **Retire the old records.** When no supported plugin version reads only the old records, the plugin deletes each old record with a NIP-AR deletion whose `prev` is the old revision that the task was copied from. An edit can reach the old record after the copy, for example from a client that read it before the task existed. The deletion then fails with a conflict, because the old head is no longer the copied revision. The plugin reads the old head, applies its change to the task as a normal edit, stores that revision ID as the copied one, and sends the deletion again with it as `prev`. The plugin MUST NOT delete an old record with a `prev` that it has not copied. After the deletion, NIP-AR accepts only a restore on the old record, so a late edit fails and its writer reads the task.
