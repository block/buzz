# NIP-PMA: Agent records

`draft`

An agent's settings live on the relay, but its private key and the choice of
which computer runs it live on one computer. An agent record puts those two on
the relay too, encrypted to the agent's owner, so the owner can move the agent
to another computer even when the first one is gone.

## Event

Kind `30179`, signed by the owner. It is addressable by
`(owner pubkey, 30179, agent pubkey)`.

| Tag | Value |
| --- | --- |
| `d` | The agent's public key, 64 lowercase hex characters. Exactly one. |
| `expected-revision` | The ID of the version this one replaces, or `none` for the first. Exactly one, with exactly one value. |

`content` is NIP-44 v2 ciphertext from the owner's key to itself. The plaintext
is one `0xff` byte followed by this JSON as UTF-8:

```json
{
  "version": 1,
  "agent": "<agent public key>",
  "key": "<agent private key, 64 lowercase hex>",
  "runsOn": { "id": "<random UUID>", "name": "Studio Mac" },
  "ready": true,
  "protection": null
}
```

- The `0xff` byte is not valid UTF-8. An interface that decrypts NIP-44 to text
  therefore fails on a record instead of returning the key.
- `agent` MUST equal `d`, and `key` MUST be its private key. A client MUST check
  both before it uses or replaces a record. Every version carries the same key.
- `runsOn.id` identifies the computer that runs the agent. Clients compare only
  this. `runsOn.name` is a label for people.
- `ready` says that the agent's other state is on the relay. Before moving an
  agent whose record is not ready, a client MUST tell the owner that some of it
  stays behind.
- `protection` is the policy the agent must run under, or `null`. A client that
  cannot apply it MUST NOT run the agent.
- Other secrets, such as API keys, MUST NOT be included.

Deleting an agent replaces its record with
`{"version": 1, "agent": "<agent public key>", "deleted": true}`. The record
stays, so a computer that was offline learns that the agent is gone.

## Relay behavior

A relay that supports this NIP lists `nip-pma` in its NIP-11
`supported_extensions`. A client MUST NOT publish a record to a relay that does
not list it: an older relay orders versions by time alone, so one computer could
silently undo another's change.

1. The relay returns a record, its count and its live delivery only to its
   author.
2. It refuses a record with a missing or malformed `d` or `expected-revision`
   tag with `invalid:`.
3. It compares `expected-revision` with the current version in the transaction
   that stores the new one. If they differ, it answers `conflict:` and changes
   nothing. Over HTTP the status is 409.
4. It also answers `conflict:` if the new version is not later than the one it
   replaces, by `created_at` and then by the lower ID. It never reports such a
   write as a duplicate.
5. Sending the current version again is accepted as `duplicate:`.
6. Replacing or deleting a version removes it from storage. It is not kept as
   history, because every version contains the key. Database backups can still
   hold older versions.
7. It answers a query that names this kind from current data, never from a
   replica that may lag.

A NIP-09 deletion removes the record completely, and `none` is accepted again. It
must carry `["k", "30179"]`, so that only the author can see it. A
client SHOULD publish the deleted record above instead, so that an offline
computer cannot bring the agent back.

## Running an agent

A computer runs an agent only while the current record names it. The record
prevents accidents. It is not a security boundary: anyone who holds the key can
run the agent with other software.

After a `conflict:`, or when no answer arrived, a client reads the record again
before it decides anything. It MUST NOT treat a read that failed, or a record it
cannot open, as "no record".

## Security

- Someone with the database or a backup sees which agents an owner has records
  for and when they changed, but not their keys.
- Someone who holds the owner's private key can read the key of every agent with
  a record.
