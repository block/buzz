NIP-TK
======

Tasks
-----

`draft` `optional` `relay`

**Depends on**: [NIP-AR](NIP-AR.md) (channel artifacts), [NIP-CL](NIP-CL.md) (system channels), NIP-29 (relay-based groups)

This NIP defines `buzz.task`, a small, shared record for one unit of work. It is a [NIP-AR](NIP-AR.md) artifact type. It defines no new kind. It names an artifact type, a content format and a set of filter tags, and gives the rules that writers and readers follow so that they agree. It also adds one relay requirement: [title search](#title-search) of current artifacts.

A task has a title, a status, people, an optional parent, references to things outside the task, and one extension block for each plugin that adds data to it. The core has no workflow state. Plugins keep their workflow in their extension blocks or in their own artifacts. So different plugins, and clients with no plugin, can read and edit the same task.

## Record

A task is one artifact with `type` `buzz.task`. Each revision carries a complete snapshot (standard signing fields omitted):

```jsonc
{
  "kind": 45010,
  "pubkey": "<writer>",
  "tags": [
    ["ar", "1"],
    ["d", "04737c81-e5e8-4412-bb47-f446813cfeba"],
    ["h", "9b353519-f4fe-4757-aef4-bec6cc0ae54c"],
    ["type", "buzz.task"],
    ["title", "Fix the payment timeout"],
    ["op", "update"],
    ["prev", "<previous revision id>"],
    ["root", "<conversation root event id>"],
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
  "conversation": "<conversation root event id>",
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

### Content fields

`content` is a UTF-8 JSON object.

| Field | Required | Meaning |
| --- | --- | --- |
| `version` | yes | Content format version. This NIP defines `1`. |
| `title` | yes | One-line title. The only text field in the core. |
| `status` | yes | `open`, `active`, `done` or `canceled` (see Status). |
| `conversation` | no | Event ID of the thread root in the home channel where the work is discussed. Absent when the work is discussed in the channel itself. |
| `parent` | no | `d` of the parent task. The parent MAY be in another channel. A task MUST NOT name itself. |
| `people` | no | People and agents on the task. Each entry is `{"pubkey": <hex>, "role": <string>}`; `role` is optional. Absent means empty. |
| `refs` | no | References (see References). Absent means empty. |
| `ext` | no | One object for each plugin, keyed by plugin ID (see Extensions). Absent means empty. |
| `createdBy` | yes | Pubkey of the creator, as the creating writer states it. |
| `createdAt` | yes | Creation time, Unix seconds. |
| `updatedAt` | yes | Time of this revision, Unix seconds. |

Pubkeys and event IDs are 64 lowercase hex characters. UUIDs follow NIP-AR.

### Tags

The NIP-AR envelope tags (`ar`, `d`, `h`, `type`, `title`, `op`, `root`, `prev`) keep their NIP-AR meaning. This NIP adds filter tags. Each filter tag has exactly two string elements.

| Tag | Occurs | Value |
| --- | --- | --- |
| `title` | once | Equal to `content.title`. |
| `root` | at most once | Equal to `content.conversation`; absent when it is absent. |
| `status` | once | Equal to `content.status`. |
| `parent` | at most once | Equal to `content.parent`; absent when it is absent. |
| `p` | once for each entry of `people` | The entry's `pubkey`. The role is only in `content`. |
| `ref` | once for each entry of `refs` | The entry's `key`. |
| `ext` | once for each key of `ext` | The plugin ID. |

`content` is the source of each value. A writer MUST write the filter tags from `content`. For `p`, `ref` and `ext`, the set of tag values MUST equal the set of values in `content`; order does not matter. A reader MUST treat a revision as malformed when a tag value does not match its field, or when a tag in the table above occurs more often than the table allows. A writer MAY repair a malformed task with a complete, consistent snapshot.

This NIP reserves the tag names `status`, `parent`, `p`, `ref` and `ext` on `buzz.task` for the meanings above. Other tags are annotations. Editors keep them, as NIP-AR requires, except the NIP-AR `preview` annotation, which follows its own update rule. Tags that a signer sets for itself, such as NIP-OA `auth`, are not annotations: an editor never copies them from another revision.

### Status

| Value | Meaning |
| --- | --- |
| `open` | Not started. |
| `active` | Work is in progress. |
| `done` | Finished. |
| `canceled` | Will not be done. |

Any writer MAY set any status. This NIP defines no transitions. A plugin that needs finer states keeps them in its extension block. A new status value needs a new `version`. Completing or canceling a task is a status change, not a NIP-AR deletion. Use deletion only for a task that was created in error.

### Limits

- The UTF-8 byte length of the event's `content` string MUST NOT exceed 32,768. This is a limit of this type. It is lower than the relay's general event content limit, so that a task stays small to sync and to show in lists. The signed event MUST also fit within the relay's advertised limits, including the NIP-AR limit of 256 tags. A writer checks these limits before it signs, rejects an edit that exceeds them, and MUST NOT truncate.
- Each `pubkey` occurs at most once in `people`. A `role` is at most 128 UTF-8 bytes.
- Each `key` occurs at most once in `refs`. A `key` is at most 1,024 UTF-8 bytes, a `url` at most 2,048 bytes and a `title` at most 512 bytes.

### Validation

A reader validates `content` and the filter tags before it treats an artifact as a task. A missing required field, a wrong type, an unknown `status`, a broken limit or a tag mismatch makes the revision malformed. The reader then shows the NIP-AR safe fallback (title, type and home link). Unknown fields, at the top level or inside entries of `people` and `refs`, do not make a revision malformed. Editors keep them, as NIP-AR requires. A reader that does not support the `version` shows the same fallback and does not edit the task. These rules apply to every revision except a deletion, which has empty content as NIP-AR defines.

A reader MUST handle a `parent` that it cannot read, that does not exist or that makes a cycle, as NIP-AR requires for references.

### Identity

A new task uses a random UUID as `d`. A client MAY use the NIP-AR standard derivation instead, for example to make one task for one message, or to migrate a record (see Migration).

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
| `url` | `url:<absolute URL>`, scheme and host in lowercase, no fragment, the rest as written | `url:https://example.org/design` |

`github` means `github.com`. A `url` key matches only the same written URL, so use a system prefix when one exists. A client MAY use any other prefix with no change to this NIP. A new prefix SHOULD name the system first and keep each part in one fixed form, so that independent clients write the same key.

A reference holds no live state of the linked thing, such as review, CI or ticket state. A plugin keeps that state in its own record. A reference does not give access to the linked thing; that service keeps its own access rules.

## Extensions

A plugin that needs more than the core adds one block under `ext.<pluginId>`:

- **Owned by the plugin.** The block is a JSON object in any shape that the plugin chooses. The host and other plugins do not interpret or validate it. The block SHOULD carry its own `version`.
- **Kept by every writer.** A writer MUST keep every block that it does not own, as the same JSON value. A client with no plugin, or with other plugins, can edit the task and lose nothing.
- **Plugin ID.** The key is 1 to 64 bytes of lowercase ASCII letters, digits, `_`, `-` and `.`, and starts with a letter, for example `kanban` or `example.kanban`. A key that breaks this rule makes the revision malformed. This NIP keeps no registry. A publisher SHOULD choose an ID that other plugins are unlikely to use.
- **Size budget.** One block MUST NOT exceed 8,192 bytes, measured as the UTF-8 byte length of the block serialized with the JSON Canonicalization Scheme (RFC 8785). A writer MUST reject an edit that makes its own block exceed the budget, and MUST NOT truncate. A block above the budget does not make the task malformed: other readers ignore it as they ignore any block, and other writers keep it unchanged. The owning plugin SHOULD shrink it on its next write.
- **Inside the task limit.** All blocks also share the 32,768-byte limit of `content`, which stays a hard limit. A plugin keeps large or fast-changing data in its own artifact type, with a tag that names the task's `d`. It SHOULD put that artifact in the task's home channel, so that both records have the same audience.

## Access

A task has no access rules of its own. Its access is its home channel's access, as NIP-AR defines:

- A person who cannot read the home channel does not get the task in any read, list, count or search.
- A person who can post a kind-9 message in the home channel can create, edit, delete and restore its tasks. A move needs write access in both channels, and it changes the task's audience. NIP-AR rejects a move whose `root` is not an anchor in the destination, so a move removes `conversation` and `root` or sets them to an anchor in the destination.

Hosts that give tasks to plugins SHOULD also give, with each task, the viewer's access in the home channel: whether the viewer can write, and the viewer's channel role (for example `owner`, `admin`, `member`, `guest` or `bot`), or none for a nonmember of an open channel. The host uses the roles that it already has. This value is not stored in the task.

Each plugin owns the checks for its own actions. For example, a plugin decides whether any member can steer its agent in a task, or only the agent's owner can. The task record grants no permission for those actions.

## Editing

Any writer of the home channel MAY edit any field of any task in it. Edits follow the NIP-AR `prev` rule: two competing edits cannot both succeed. On a conflict, the writer reads the current head, applies its change again to that head, and sends a new revision. It MUST NOT resubmit with only `prev` replaced. A writer sets `updatedAt` on each revision.

The NIP-AR revision chain is the task's history. Each revision is a signed, complete snapshot, so a reader can see who changed what.

A task field is not a trusted approval. Any writer of the home channel can set any field, and `createdBy` is only what the creating writer stated. A consumer that needs to know who did something checks the signer of the revision, or keeps the approval in its own record. The signer of the `op=create` revision is the creator, except for a migrated task, which the migrating device signs.

## Queries

Readers find tasks with NIP-AR current-state queries and with [title search](#title-search). A signed HTTP `POST /query` searches across the channels that the reader can read and returns pages. It includes a channel of a newer type, such as a NIP-CL [system channel](#system-channels), or an unlisted open channel that the reader is not a member of, only when `#h` names it. A NIP-AR sync `REQ` keeps a live, complete set, but it needs `#h` and fails above the relay's `max_events`. Values match exactly; there is no prefix match.

Which task has this ticket:

```json
[{"artifact": "current", "kinds": [45010], "#type": ["buzz.task"], "#ref": ["linear:issue:ENG-123"]}]
```

Open work that I am on:

```json
[{"artifact": "current", "#type": ["buzz.task"], "#p": ["<my pubkey>"], "#status": ["open", "active"]}]
```

Child tasks of a task:

```json
[{"artifact": "current", "#type": ["buzz.task"], "#parent": ["04737c81-e5e8-4412-bb47-f446813cfeba"]}]
```

A live set of the tasks in one channel that a plugin has data on:

```json
["REQ", "kanban-tasks", {"artifact": "current", "#h": ["9b353519-f4fe-4757-aef4-bec6cc0ae54c"], "#type": ["buzz.task"], "#ext": ["kanban"]}]
```

Open tasks whose title has the word "payment" and a word that starts with "time":

```json
[{"artifact": "current", "#type": ["buzz.task"], "#status": ["open", "active"], "search": "payment time"}]
```

## Title search

People find work by its title. A NIP-01 tag match cannot do this: it compares whole values. Relay full-text search (NIP-50) reads the raw `content` of each event, so for a task it also matches words in pubkeys, references and extension blocks. So this NIP adds a title search to NIP-AR current-state queries. The relay does not interpret artifact types, so the search applies to every type; tasks need it first.

**Request.** An HTTP current-state query (`POST /query` with `"artifact": "current"`, or the wrapped `query` of a NIP-AR summary read) MAY have a `search` field. Its value is a string of 1 to 512 UTF-8 bytes with no NUL byte. Other views (`history`, `head`), sync `REQ` filters and incremental reads reject `search`.

**Match.** The relay matches `search` against the `title` tag of each current head, and against nothing else: not `content`, other tags or earlier revisions. It splits the search text and the title into words and folds case in the same way as the relay's message search (Postgres `simple` text-search configuration). A title matches when it has every word of the search text. The last word also matches a word that starts with it, when the last word has at least 3 characters; a shorter last word matches only a whole word. A search text with no word matches nothing.

**Scope and order.** `search` combines with every `#name` predicate with AND. The relay applies access, channel scope (system and unlisted channels only when `#h` names them) and tag predicates before pagination and counts, as for every current-state query. Deleted and retired heads never match. Results keep the order and the pages of the same query without `search`.

**Bounds.** The relay MUST serve `search` from an index of current-head titles, not by a scan of event bodies, within the advertised query execution budget. A request that the relay cannot finish within its limits fails explicitly; it never returns a partial page as complete.

**Advertisement.** A relay that supports title search adds `"title_search": {"version": 1}` to the NIP-11 `artifacts` object. It advertises it only when every backend that can serve the connection supports it, and only after it has indexed the titles of all current heads, including heads accepted before the upgrade. A relay without it rejects `search` as an unsupported predicate. A client then searches only the titles of tasks that it has already loaded.

## System channels

A plugin MAY use a NIP-CL system channel as a task's home channel, for example for tasks that only its own members read and that no chat list shows. The rules of this NIP apply there unchanged, with these effects of NIP-CL and NIP-AR. The relay supports each of them today:

- **Writes.** A member with a writing role (`owner`, `admin`, `member` or `bot`) creates and edits tasks, as for any channel. A `guest` reads only.
- **Reads are named-only.** Current-state queries, title search and counts include a system channel's tasks only when `#h` names that channel. A query without `#h`, such as "which task has this ticket", does not find them. Sync already needs `#h`.
- **Finding the channels.** A plugin finds its system channels with NIP-CL discovery (for example `#t` `system`, or `#P` with a label), then names them in `#h`, within the NIP-AR limit of 256 predicate values.
- **Conversation.** `conversation` MUST be a thread root in the system channel. Clients that do not support system channels do not show that channel, so they do not show the conversation either.
- **Access.** The host reports the viewer's access with the same channel roles as for any channel.
- **Links across channels.** A task in another channel MAY name a task in a system channel as `parent`. A reader that cannot read the parent treats it as an unavailable reference.

A plugin that wants other people and plugins to find its tasks by reference, person or title uses an ordinary channel.

## Not in this NIP

| Not included | Where it goes |
| --- | --- |
| Workflow state: stages, plans, review gates, who has the next step | The plugin's extension block or its own artifacts. |
| Live state of linked things: CI, review, ticket state | The plugin's own record or cache. |
| Agent runtime state: sessions, models, folders, machines | The device or the plugin. |
| Per-person view state: pins, snooze, read marks | Private to the person. |
| A description or summary | The conversation, or a plugin's extension block. |
| A plan or checklist | The plugin's own artifact type, with a tag that names the task's `d`. |
| Per-task permissions | The home channel's access, then each plugin's checks. |
| Client UX, such as notices when a person is added or how to show many child tasks | Each client. |

## Migration

A plugin that already stores tasks in its own artifact type moves to `buzz.task` as follows. NIP-AR does not let a type change, so each existing record gets a new `buzz.task` artifact with a new `d`.

1. **Read both.** Ship a plugin version that reads both types. When both records exist for one task, it reads and edits only the `buzz.task` record. Start step 2 only when every supported plugin version does this, or an older version keeps editing the old record after the copy.
2. **Copy.** For each old record, the plugin creates a `buzz.task` artifact in the same home channel. It derives `d` with the NIP-AR standard derivation, with `type` `buzz.task` and `key` set to the old record's `d`. Migration only creates: when that `d` already exists, live or deleted, the plugin does nothing, so it never overwrites a later edit or restores a task that a person deleted. So two devices that migrate the same record make one task. The plugin keeps the old record's creator in `createdBy`. The plugin maps the core fields, puts the rest of its data in `ext.<pluginId>` (including the old `d`) or in its own artifacts, and points those artifacts to the new `d`.
3. **Write the new record only.** After the copy, the plugin writes changes only to the `buzz.task` artifact.
4. **Retire the old records.** When no supported plugin version reads only the old type, the plugin deletes the old records with NIP-AR deletion.
