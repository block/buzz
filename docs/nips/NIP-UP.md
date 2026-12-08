NIP-UP
======

User Preferences
----------------

`draft` `optional`

This NIP stores a user's synced preferences (sidebar layout, stars, mutes, sort and filters, channel templates, thread follows, read state) as [NIP-AR](NIP-AR.md) artifacts in a private [NIP-CL](NIP-CL.md) system channel, the **preferences channel**. Channel membership decides who can read and edit them, so a user can let their agents, or another person, manage their preferences by adding them to the channel.

It defines no new kind and no relay behavior. It names an artifact type, a content format, and the rules that writers and readers follow so that they agree. It follows "Agent and team config" and "Agent attention" in [NIP-AP](NIP-AP.md).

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

A client stores preferences on a relay only when the relay's [NIP-11](11.md) document shows that it supports NIP-CL system channels and labels, and NIP-AR artifacts with sync and the `head` view. On any other relay, the client keeps the `kind:30078` records and MUST NOT create a preferences channel.

## Preferences channel

| Channel | One per | Created by | Family label | Subject label |
| --- | --- | --- | --- | --- |
| Preferences channel | user, in each community | the user | `user-preferences` | the user's 64-character lowercase hex pubkey |

The user's client creates the channel with a kind:9007 that carries `["channel_type", "system"]`, both labels as `t` tags, and no `visibility` or `ttl` tag. The channel MUST be private and MUST NOT have a TTL. The user MUST NOT change its labels.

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

In both cases the client keeps only channels whose type is `system`, whose kind:39000 has the NIP-29 `private` tag and no `public` tag, whose labels include `user-preferences`, and whose `P` equals the subject label. It MUST NOT put the family label in the same `#t` filter as the subject label, because values in one filter combine with OR. When more than one channel remains for one user, every client uses the oldest, by NIP-CL's "Choosing one channel" rule. A client creates the channel only when this query returns none, and MUST NOT delete or archive a channel because it was not selected.

An agent acts on the preferences of a user only when that user is the agent's owner, as its [NIP-OA](NIP-OA.md) attestation names, or when the user asked it to in a request the agent can verify. Membership alone tells the agent it may, not that it should.

### Roster

The user adds a member with the `member` role to let it edit preferences, or with the `guest` role to let it read them. Removing a member stops its reads and writes at once. Records it already wrote stay until a writer changes them.

Adding a member is a disclosure decision: every member reads the whole set, including mutes and the names of the user's sections. A client that adds a member SHOULD say so.

The channel's role rules are those of NIP-AP "Membership": only the user, as owner, or an admin can remove someone else or change a role, and no member can remove or demote the user. A member with a writing role can add a key that is not yet in the channel as a `member`, `bot` or `guest`, subject to that key's add policy, so a member can widen who reads the set. The roster shows each change.

## Records

Each preference is one artifact of type `buzz.user-preference`:

```jsonc
{
  "kind": 45010,
  "pubkey": "<writer>",
  "tags": [
    ["ar", "1"],
    ["d", "<d>"],
    ["h", "<preferences channel>"],
    ["type", "buzz.user-preference"],
    ["title", "channel-workspaces"],
    ["op", "create"]
    // and ["prev", "<event id>"] on every later revision
  ],
  "content": "{\"schema\":\"user-preference/v1\",\"key\":\"channel-workspaces\",\"value\":{...}}"
}
```

- **Key.** The `d` tag of the `kind:30078` record this artifact replaces, for example `channel-workspaces` or `read-state:<slot>`. It is 1 to 128 characters from `a-z`, `0-9`, `.`, `:`, `_` and `-`. A preference that has no `kind:30078` record yet takes a new key under the same rule.
- **`d`.** NIP-AR's standard derivation (NIP-AR, "Deterministic identity and the ensure flow") with `h` = the preferences channel, `type` = `buzz.user-preference` and `key` = the key. Two writers that add the same key use the same `d`.
- **Title.** The key. Only members and the relay can read it.
- **Content.** A UTF-8 JSON object with exactly the fields `schema`, `key` and `value`. `schema` is `user-preference/v1`. `value` is the JSON value that the `kind:30078` record's content decrypts to, unchanged. Its format belongs to the client family that defines the key, not to this NIP, so moving a record changes where it lives and who can edit it, not what it says.
- **Tags.** The `kind:30078` record's own client tags, such as `["t", "read-state"]`, are copied onto the artifact, so the same tag filters find it. Readers ignore tags they do not know, and editors keep them, as NIP-AR requires. Tags that a signer sets for itself, such as NIP-OA `auth`, belong to that revision's signer and are never copied.
- **Size.** The signed event MUST fit within the relay's advertised event-size limits. Writers check the limit on the signed event, reject an edit that exceeds it, and MUST NOT truncate.
- **Deletion.** A `delete` revision has empty content and no `title`, as NIP-AR defines. It replaces a NIP-09 deletion of the old record.

A reader accepts a record only when its `d`, `type` and `h` match the channel it was read from and its content's `key` matches `d`. A record that does not parse, has an unknown `schema`, or breaks these rules is **invalid**: the reader skips it, keeps the other records, and treats that key as unavailable rather than absent.

## Writing

Every edit is a new NIP-AR revision that names the current revision in `prev`. Before an edit, a writer reads the current revision. On conflict, it re-reads, reapplies its change to the new value, and publishes again; it MUST NOT resubmit with only `prev` replaced. Where a key's format already defines a merge for concurrent writers (for example read-state frontiers), the writer uses it. Otherwise the edit fails and the writer shows the conflict.

A writer that is not one of the user's clients MUST NOT write a key whose format it does not implement. An agent tool that files a conversation writes `channel-workspaces` with that key's rules; it does not write read state.

## Reading

A reader holds the set with one NIP-AR sync of the preferences channel, filtered by type. A key whose artifact is present uses its value. A key whose artifact is absent has no stored preference. A reader MUST NOT fall back to the `kind:30078` record for a key once the user's client has moved that family (see "Moving to the channel"), because that record no longer changes.

A member that is not the user reads the same set. It sees the user's layout as the user does, not its own.

## Moving to the channel

The user's client moves one family of keys at a time:

1. It finds the preferences channel, or creates it if Discovery returns none.
2. For each `kind:30078` record in the family, it creates the artifact with the record's value by NIP-AR's ensure flow. If the artifact already exists and is live, it leaves it unchanged.
3. Once every create in the family is confirmed, it reads and writes that family only in the channel.

The client MAY keep writing the `kind:30078` records for a release, so that older clients of the same user keep a current copy. Writes that older clients make after the move are not read back. A client that moves a family MUST NOT delete its `kind:30078` records until the user's other clients no longer read them.

Families move in this order, each when its client is ready:

1. **Sidebar:** `channel-sections`, `channel-workspaces`, `channel-stars`, `channel-mutes`, `channel-sort`, `channel-filter`, `channel-workspace-sort` and `channel-workspace-filter`. These change only when the user acts, and they are what agents most need to edit.
2. **Channel templates:** the records tagged `buzz-channel-kit-v1`, `buzz-me-kit-v1`, `buzz-channel-kit-v2`, `buzz-team-payload-v1` and `buzz-team-text-v1`.
3. **Thread follows and read state** ([NIP-RS](NIP-RS.md)): `thread-follows:<slot>` and `read-state:<slot>` with their override and unread records. These are written as the user reads, many times a day on every device, and NIP-AR keeps every revision until retention expires it. A client moves them only once the community's retention policy bounds that history. Until then they stay `kind:30078` records, and the preferences channel holds none of them.

## Older clients

Clients that do not implement this NIP do not see the preferences channel, because NIP-CL leaves system channels out of reads that do not name them. They keep reading and writing the `kind:30078` records, so they show the layout as it was when the user's newer client last wrote it.

## Security considerations

- **The relay can read preferences.** They are not encrypted. A user who needs a preference hidden from the relay keeps it as an encrypted `kind:30078` record, and no member can then read it.
- **Readers trust the roster, not signers.** Any member with a writing role can change any preference, including mutes, which can hide messages from the user. Keep the roster to the user's own agents and the people the user trusts with their layout.
- **Labels grant nothing.** An owner or admin of another system channel that the user created can label it `user-preferences` with the user's key. If that channel is older, readers use it. Give `admin` in the user's system channels only to people who could manage their preferences.
- **A writer can take a key.** A member that knows the channel's ID can derive a key's `d` and use it first in another channel, so that key cannot be created here. Removing the member does not undo it. Clients report the failed create.
- **Values are untrusted input.** A preference names channels, sections and settings. Writing one grants no access to a channel it names, and a reader still checks the user's membership before it shows a channel.
- **Removals are history.** Every revision stays under the community's retention policy, so a removed section name can still be read by members and the relay.
