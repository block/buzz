NIP-UP
======

User Preferences
----------------

`draft` `optional`

This NIP stores a user's synced preferences (sidebar layout, stars, mutes, sort and filters, channel templates, thread follows, read state) as [NIP-AR](NIP-AR.md) artifacts in a private [NIP-CL](NIP-CL.md) system channel, the **preferences channel**. Channel membership decides who can read and edit them, so a user can let their agents, or another person, manage their preferences by adding them to the channel.

It defines no new kind and no relay behavior. It names artifact types, a content format, and the rules that writers and readers follow so that they agree. It follows "Agent and team config" and "Agent attention" in [NIP-AP](NIP-AP.md).

## Motivation

Buzz clients keep these preferences as NIP-78 `kind:30078` events, NIP-44 encrypted to the user's own key. Only the user's key can read or sign them. An agent the user trusts cannot read the layout or change it, so agent tools that file a conversation or create a sidebar section have to ask one of the user's running clients to do it. On a device without such a client, or for a cloud agent, nothing works.

A system channel exists to control who can read some data (NIP-CL, "System channels"). Putting preferences in one gives them the access model every other Buzz record already has: the relay enforces it, the roster shows it, and the user changes it by adding or removing a member.

The tradeoff is that the relay can read the records. Encrypted to the user's own key, it could see only their coordinates, sizes and times. The user's channel memberships, which most of a sidebar describes, are visible to the relay either way.

## Roles

- **user:** the key the preferences belong to. The user creates the preferences channel and is its only member with the `owner` role.
- **member:** a member of the preferences channel whose role is not `guest`. Every member can write records.
- **guest:** a member with the `guest` role. A guest can read records but not write them.
- **writer:** a client that changes a record: one of the user's clients, or a client or agent runtime of another member.
- **reader:** a client that reads the set.

## Relay support

A client stores preferences on a relay only when the relay's [NIP-11](11.md) document shows that it supports NIP-CL system channels and labels, and NIP-AR artifacts with sync and the `head` and `history` views, with a sync `max_events` of at least twice the family limit (see "Limits"). On any other relay, the client keeps the `kind:30078` records and MUST NOT create a preferences channel.

## Preferences channel

| Channel | One per | Created by | Family label | Subject label |
| --- | --- | --- | --- | --- |
| Preferences channel | user, in each community | the user | `user-preferences` | the user's 64-character lowercase hex pubkey |

The user's client creates the channel with a kind:9007 that carries `["channel_type", "system"]`, both labels as `t` tags, and no `visibility` or `ttl` tag. The channel MUST be private and MUST NOT have a TTL. The user MUST NOT change its labels.

Right after creating it, the user's client writes the channel's **designation**: the `meta.channel` record (see "Records"), signed by the user, whose value is `{"channel": "<channel id>", "user": "<user pubkey>"}`. Labels are only a hint, since any owner or admin of a channel can change them. The designation is what makes a channel the user's preferences channel, and only the user can sign it.

### Discovery

The user's client finds the channel by creator and subject label:

```
{kinds: [39000], "#P": [<user>], "#t": [<user>]}
```

A member that is not the user finds the channels it belongs to, opting in to system channels:

```
{kinds: [39002], "#p": [<member>], "#t": ["system"]}
```

then reads those channels' kind:39000 by `#d`.

In both cases the client keeps only channels whose type is `system`, whose kind:39000 has the NIP-29 `private` tag and no `public` tag, whose labels include `user-preferences`, and whose `P` equals the subject label. It MUST NOT put the family label in the same `#t` filter as the subject label, because values in one filter combine with OR. These are the **candidates**. A candidate is **designated** when the newest revision of its `meta.channel` record that the user signed names that candidate and that user (see "Meta records"). Revisions other members signed are ignored here. A candidate with no such revision is not a preferences channel, whoever labeled it or wrote in it, and does not stop the user's client from creating one.

The client uses the oldest designated candidate, by NIP-CL's "Choosing one channel" rule, and creates a channel only when no candidate is designated. No client deletes or archives a candidate. When the user's client finds more than one designated candidate, for example because two devices created one at the same time, it uses the oldest and shows the user the others: they can hold edits made before either device saw the other, and different members. It does not copy records or members between them on its own, because that would disclose them to another roster. A member that can see only a newer one uses that one until the user resolves it.

An agent acts on the preferences of a user only when that user is the agent's owner, as its [NIP-OA](NIP-OA.md) attestation names, or when the user asked it to in a request the agent can verify. Membership alone tells the agent it may, not that it should.

### Roster

The user adds a member with the `member` role to let it edit preferences, or with the `guest` role to let it read them. Removing a member stops its reads and writes at once. Records it already wrote stay until a writer changes them.

Adding a member is a disclosure decision: every member reads the whole set, including mutes and the names of the user's sections. A client that adds a member SHOULD say so.

The channel's role rules are those of NIP-AP "Membership": only the user, as owner, or an admin can remove someone else or change a role, and no member can remove or demote the user. A member with a writing role can add a key that is not yet in the channel as a `member`, `bot` or `guest`, subject to that key's add policy, so a member can widen who reads the set. NIP-CL's `admin_adds` setting would stop that, but relays allow it only on stream and forum channels. The roster shows each change.

## Records

Each preference is one artifact whose type names its **family**: `buzz.user-preference.<family>`, where the family is `sidebar`, `templates`, `thread-follows`, `read-state` or `meta` (see "Meta records" and "Moving to the channel"). A family that a later client defines takes a new name of 1 to 32 characters from `a-z`, `0-9` and `-` that starts with a letter, as NIP-AR type components require. Each key belongs to exactly one family:

```jsonc
{
  "kind": 45010,
  "pubkey": "<writer>",
  "tags": [
    ["ar", "1"],
    ["d", "<d>"],
    ["h", "<preferences channel>"],
    ["type", "buzz.user-preference.sidebar"],
    ["title", "channel-workspaces"],
    ["op", "create"]
    // and ["prev", "<event id>"] on every later revision
  ],
  "content": "{\"schema\":\"user-preference/v1\",\"key\":\"channel-workspaces\",\"value\":{...}}"
}
```

- **Key.** The `d` tag of the `kind:30078` record this artifact replaces, for example `channel-workspaces` or `read-state:<slot>`. A moved key is that `d` tag verbatim, 1 to 512 UTF-8 bytes, so that the client family that defines it finds it under the same name; channel-template keys, for example, contain `%`, uppercase letters and `!~*'()`. A preference that has no `kind:30078` record yet takes a new key of 1 to 128 characters from `a-z`, `0-9`, `.`, `:`, `_` and `-`. Keys starting with `meta.` are reserved for this NIP (see "Meta records").
- **`d`.** NIP-AR's standard derivation (NIP-AR, "Deterministic identity and the ensure flow") with `h` = the preferences channel, `type` = the family's type and `key` = the key. Two writers that add the same key use the same `d`.
- **Title.** The key. Only members and the relay can read it.
- **Content.** A UTF-8 JSON object with exactly the fields `schema`, `key` and `value`, or, in a mover's **tombstone** (see "Moving to the channel"), exactly `schema`, `key` and `"deleted": true`. `schema` is `user-preference/v1`. `value` is the JSON value that the `kind:30078` record's content decrypts to, unchanged. Its format belongs to the client family that defines the key, not to this NIP, so moving a record changes where it lives and who can edit it, not what it says.
- **Tags.** The `kind:30078` record's own client tags, such as `["t", "read-state"]`, are copied onto the artifact, so the same tag filters find it. Readers ignore tags they do not know, and editors keep them, as NIP-AR requires. Tags that a signer sets for itself, such as NIP-OA `auth`, belong to that revision's signer and are never copied. The `mover` tag (see "Moving to the channel") is set only by a mover's copy writes; every other writer drops it when it edits a key.
- **Size.** The signed event MUST fit within the relay's advertised event-size limits. Writers check the limit on the signed event, reject an edit that exceeds it, and MUST NOT truncate.
- **Deletion.** A `delete` revision has empty content and no `title`, as NIP-AR defines. It replaces a NIP-09 deletion of the old record.

A reader accepts a record only when its `type` and `h` match the channel it was read from, its `d` is the derivation of its content's `key` (see `d` above), and its `title` equals that key. A record whose `d` is not the derivation of its `key` is kept under its own `d` and names no key, so it cannot hide the record that key does name. A record that does not parse, has an unknown `schema`, or breaks another of these rules is **invalid**: the reader skips it, keeps the other records, and treats the key of its own `d`, if any, as unavailable rather than absent.

**Imported time.** Some formats use the `kind:30078` record's `created_at`, for example the sidebar's per-leaf registers, which stamp imported values with it and order later edits after it. In the channel, the artifact revision's `created_at` takes its place. An import revision carries `["legacy_created_at", "<unix seconds>"]` with the original record's `created_at`, and a reader uses that value as the import revision's time. A reader honors it only on an accepted revision that also carries a `mover` tag (see "Reading"); editors drop it, as they drop `mover`.

### Limits

Each family is read with its own sync (see "Reading"), so a family that grows too large cannot stop the others from loading. The sidebar and meta families have a fixed, small set of keys.

A family holds at most 1,024 records. Tombstones are live heads and count toward it; the user's client MAY replace an accepted tombstone (one tagged with the committed mover) with a NIP-AR `delete` once the family is moved. A writer counts the family's records before a `create` and refuses one that would pass that limit, and shows the error. The count is not atomic: writers that create different keys at once can pass it. The relay's sync `max_events` is at least twice the limit, so passing it needs more than 1,024 concurrent creates in one family, by members the user added. If a family's sync still fails because the set is too large, that family is unavailable and the others are not.

### Meta records

Two kinds of record describe the channel itself rather than a preference:

| Key | Value | Written |
| --- | --- | --- |
| `meta.channel` | `{"channel": "<channel id>", "user": "<user pubkey>"}` | once, when the channel is created (see "Preferences channel") |
| `meta.moved.<family>` | `{"family": "<family>", "state": "moving", "mover": "<random id>", "until": <unix seconds>}`, then `{"family": "<family>", "state": "moved", "mover": "<the same id>"}` | by the client that moves the family (see "Moving to the channel") |

Meta records are in the `meta` family, type `buzz.user-preference.meta`. `<family>` names one of the other families. A `mover` is at least 128 random bits, as 32 lowercase hex characters.

A meta record's state is that of its newest revision the user signed, which a reader finds with NIP-AR's history view; revisions other members signed are ignored. A meta record with no revision the user signed is absent. When the current head is not that revision (another member changed or deleted it), the reader still uses that revision, and the user's client repairs the head by publishing that revision's value again, signed by the user. A client never repairs from a value it has not verified this way. When a mover's renewal or commit fails, it reads the record's newest user-signed revision. Only if that revision is still its own unexpired `moving` lease does it repair the head with that value and retry; if it is anyone else's lease or `moved`, the mover stops, whoever signed the current head. Other clients repair a `meta.moved.<family>` record in the `moving` state only after its lease has expired, so that they do not race the mover. A reader other than the user's client pages back through at most 256 revisions of a meta record; a record with no user-signed revision among them is unavailable to it. The user's client reads the whole history, so a member cannot make the user's own channel unverifiable by writing many revisions, and it repairs the head as above.

So that this history stays readable, a preferences channel MUST be exempt from age-based community retention, as NIP-AP config channels are.

## Writing

Every edit is a new NIP-AR revision that names the current revision in `prev`. Before an edit, a writer reads the current revision and the key's value, which in a moved family is that of its newest accepted revision (see "Reading"). On conflict, a writer of a format that defines a merge for concurrent writers (the sidebar's per-leaf registers, read-state frontiers) re-reads, reapplies its change to the new value with that merge, and publishes again. For every other format the edit fails and the writer shows the conflict. No writer resubmits with only `prev` replaced. A key whose head is a mover's tombstone still has its `d` in use: a writer that adds the preference again sends an `update` with `prev` set to the tombstone, not a `create`, and a writer that removes a preference uses NIP-AR `delete`.

A writer that is not one of the user's clients MUST NOT write a key whose format it does not implement, a key of a family that has not moved, or a meta record. An agent tool that files a conversation writes `channel-workspaces` with that key's rules, once the sidebar family is moved; it does not write read state.

## Reading

A reader holds each family it uses with its own NIP-AR sync of the preferences channel, filtered by that family's type, and the `meta` family with another. In a moved family, a key's value comes from its newest **accepted** revision: one that carries no `mover` tag, or whose `mover` tag names the mover in the family's `moved` state. A revision with any other `mover` is a late write from a move that did not commit; the reader skips it and reads back through the key's history (NIP-AR history view) to the newest accepted revision. A key whose newest accepted revision is a deletion or a tombstone, or that has none, has no stored preference. Because a mover writes no NIP-AR deletions, every revision that a reader must skip is a content-bearing head that the sync returns, so the reader finds each key that needs a history read from the sync alone. A reader MUST NOT fall back to the `kind:30078` record for a key in a moved family, because that record no longer changes. Losing access to the channel, or the relay no longer advertising the support in "Relay support", makes a moved family unavailable; the user's client does not go back to writing `kind:30078` records for it.

A member that is not the user reads the same set. It sees the user's layout as the user does, not its own.

## Moving to the channel

The user's client moves one family of keys at a time. A family is **moved** once its `meta.moved.<family>` state is `moved`. Until then, the user's clients read and write its `kind:30078` records, members other than the user's clients treat the family as unavailable and do not write its keys, and the channel's copies are not used.

Only one client moves a family at a time. It holds a **lease**, the `moving` state, which names it as `mover` and lasts until `until`:

1. **Find.** It finds the preferences channel, or creates and designates it if Discovery returns none.
2. **Claim.** It takes the lease with `until` at most 15 minutes ahead: a `create` of `meta.moved.<family>`, or, when the user-signed state is `moving` and its `until` passed more than 5 minutes ago, an `update` of that revision. NIP-AR lets only one of two competing writes succeed, so only one client holds the lease. A client that finds the family moved stops.
3. **Copy.** It makes the channel's copies of the family equal to the `kind:30078` records: it creates, updates or restores each key to its record's value, and writes a tombstone `update` for each copy whose record no longer exists. Every revision it writes carries `["mover", "<its mover id>"]`. A mover never sends an `op=delete` revision, because NIP-AR allows only envelope and `auth` tags on one and the fence needs the `mover` tag. A copy counts as equal only when its head carries this mover's tag, so the mover rewrites copies left by an earlier attempt even when their value matches. No one else writes the family's copies before the move, so the mover may overwrite them. It sends one write at a time and waits for the relay's `OK` before the next.
4. **Recheck.** It reads every `kind:30078` record that step 3 used again, including records of other families that a fold reads (for the sidebar, `buzz-me-kit-v1:<community>:groups:me`), and repeats step 3 for the keys they feed, so that edits made on another device during the copy are kept.
5. **Commit.** After the relay has accepted all of its copy writes, it writes `{"family": "<family>", "state": "moved", "mover": "<its mover id>"}` as an `update` whose `prev` is its own latest `moving` revision. This is the commit point: from then on every client reads and writes the family only in the channel, and no client copies its `kind:30078` records again.

The `mover` tag, not the lease, is what keeps an abandoned move out of the result. A mover that paused or lost its connection can still deliver a write after another client took over and committed, but that write names the old mover, and readers skip it (see "Reading"). Its commit fails, because its `prev` is no longer the head, and it stops, because the head is signed by the user. The lease only keeps two movers from doing the same work: before each write in steps 3 to 5 the mover reads the lease and stops if it no longer holds it or if `until` has passed by its own clock, and it renews `until` with an `update` while it works. Another client takes the lease over only 5 minutes after `until`. A client that stops partway leaves the lease to expire, and any of the user's clients can then move the family from step 2. While the lease is held, the user's other clients that implement this NIP do not edit the family. Older clients can, and their edits after step 4 are lost.

Families move in this order, each when its client is ready:

1. **`sidebar`:** `channel-sections`, `channel-workspaces`, `channel-stars`, `channel-mutes`, `channel-sort`, `channel-filter`, `channel-workspace-sort`, `channel-workspace-filter` and `main-agent`. These change only when the user acts, and they are what agents most need to edit. Today the user's client builds `channel-workspaces` by also merging older sections and assignments from `channel-sections` and from the `buzz-me-kit-v1:<community>:groups:me` record, until the record sets `legacyImportClosed`. For this family, the value that steps 3 and 4 copy to `channel-workspaces`, and compare against, is the record folded with that legacy data, with `legacyImportClosed` set. So every reader of the channel sees the same layout without reading any `kind:30078` record, and a recheck after another device's edit copies a folded value again.
2. **`templates`:** the channel-template records tagged `buzz-channel-kit-v1`, `buzz-me-kit-v1` and `buzz-channel-kit-v2`. Team payloads and texts (`buzz-team-payload-v1`, `buzz-team-text-v1`) are team content, not preferences: they move with NIP-AP team config, not here.
3. **`thread-follows` and `read-state`** ([NIP-RS](NIP-RS.md)): `thread-follows:<slot>`, `read-state:<slot>` and `read-state-unread-v2:<slot>`. These are written as the user reads, many times a day on every device, and NIP-AR keeps every revision until retention expires it. NIP-RS's full-state load, floor and orphan deletion also assume a replaceable `kind:30078` record. They move only after NIP-RS is amended for artifacts, including how their revision history is bounded in a channel that is otherwise exempt from retention; that amendment is not yet defined. Until then no client moves them, and the preferences channel holds none of them.

## Older clients

Clients that do not implement this NIP do not see the preferences channel, because NIP-CL leaves system channels out of reads that do not name them. They keep reading and writing the `kind:30078` records, so they show the layout as it was when the user's newer client last wrote it, and edits made in them after a family moved are not read back. A client that moves a family MAY keep writing its `kind:30078` records for a release, so that older clients keep a current copy, and MUST NOT delete them until the user's other clients no longer read them. A moved family does not move back: this NIP defines no rollback.

## Security considerations

- **The relay can read preferences.** They are not encrypted. A user who needs a preference hidden from the relay keeps it as an encrypted `kind:30078` record, and no member can then read it.
- **Readers trust the roster, not signers.** Any member with a writing role can change any preference, including mutes, which can hide messages from the user. Keep the roster to the user's own agents and the people the user trusts with their layout.
- **Labels grant nothing.** An owner or admin of another system channel that the user created can label it `user-preferences` with the user's key. Readers ignore it, because it has no `meta.channel` revision signed by the user, so the user's client never moves preferences into it.
- **A member can hide a key behind a stale mover tag.** A member can write a revision with an old `mover` tag. Readers skip it and use the key's newest accepted revision, so the value does not change, but it costs a history read until a writer edits the key.
- **A member can disturb meta records but not take them over.** A writer can revise or delete a meta record's head. Readers ignore that revision, because a meta record counts only by its newest user-signed revision, and the user's client restores the head.
- **A writer can take a key.** A member that knows the channel's ID can derive a key's `d` and use it first in another channel, so that key cannot be created here. Removing the member does not undo it. Clients report the failed create.
- **Values are untrusted input.** A preference names channels, sections and settings. Writing one grants no access to a channel it names, and a reader still checks the user's membership before it shows a channel.
- **Removals are history.** The channel is exempt from retention, so every revision stays: a removed section name can still be read by members and the relay until a moderator redacts it.
- **Members can widen the roster.** A member with a writing role can add another key (see "Roster"). Keep the roster to keys the user trusts with that, and check it.
