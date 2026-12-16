# Manage a community's NIP-FI requirement

Use `buzz operator propose nip-fi-policy` to enable or disable a community's
stored requirement through the deployment operator API, as an operator command.
The command needs the configured `RELAY_OPERATOR_API_ORIGIN` (`--origin`) and a
configured or Staff-granted operator signing key (`--private-key` or
`BUZZ_PRIVATE_KEY`). It sends one signed request and never retries
automatically. Read current policy and historical receipts with
`buzz operator nip-fi-policy status`, a signed
`GET /operator/communities/nip-fi-policy`.

Before rolling, close `BUZZ_NIP_FI_UPGRADES_ENABLED` on every old relay and
keep `BUZZ_NIP_FI_CHANGES=false` on new relays. Pause callers and upgrade them
for the [supported API](operator-nip-fi-policy-client.md) before deploying this
relay version. Apply the schema and roll compatible management writers across
the whole fleet. Then explicitly
enable that gate, which controls both enable and disable. Enable additionally
requires the deployment-selected issuer to be trusted and already bound to the
community. The active community must have exactly one owner; the authenticated
actor mediated by the operator must be that owner. See the
[policy contract](community-auth-upgrades.md) and [binding guide](operator-nip-fi-bindings.md).

Read current preconditions first:

```sh
buzz operator --origin https://operator.example.org nip-fi-policy status \
  --community-id c9acf9a6-37d5-4af1-8df9-92a165637b01 \
  --host team.communities.example.org
```

Save a new request file with a fresh operation UUID and the exact
`expected_policy_generation` and `expected_requires_nip_fi` from that response:

```json
{
  "operation_id": "c2ffcc20-9505-48fd-b6c7-446aa833bcd1",
  "community_id": "c9acf9a6-37d5-4af1-8df9-92a165637b01",
  "expected_host": "team.communities.example.org",
  "actor_pubkey": "<owner's registered lowercase hex public key>",
  "expected_owner_pubkey": "<same current owner's public key>",
  "expected_issuer": "https://identity.example.org",
  "requires_nip_fi": true,
  "expected_policy_generation": 0,
  "expected_requires_nip_fi": false
}
```

```sh
buzz operator --origin https://operator.example.org \
  propose nip-fi-policy enable --request policy.json
```

Then read the receipt with
`buzz operator --origin https://operator.example.org nip-fi-policy status --operation-id c2ffcc20-9505-48fd-b6c7-446aa833bcd1`.

To disable, save a **new** file/UUID with `requires_nip_fi:false`, omit
`expected_issuer`, and copy freshly read preconditions. Run `propose nip-fi-policy disable --request`
with that file. The subcommand checks the saved action before signing or
sending anything. A same-state operation also advances the generation,
creating a barrier against earlier uncommitted requests.

After `policy_conflict`, re-read current policy and use a new UUID for the revised
intent. After a timeout or lost response, keep the complete original file and UUID:
read its status or retry that exact file with the same printed `--id`. A committed replay never reapplies policy.

The command's `receipt` carries the policy `state`: `applied` (stored
disable), `pending` (enable accepted; connection closure remains unverified),
`superseded` (a later generation won) or `unavailable` (receipt target or
required trust unavailable). `nip-fi-policy status --operation-id` checks the
receipt names that operation and the signing key, then exits 0 for `applied`,
10 for `pending`, 11 for `superseded` and 12 for `unavailable`; other failures
use the CLI's usual codes (1 usage or not found, 2 network or relay, 3 auth).
A `--community-id`/`--host` read exits 0.

Inspect `mode` and `effective_required` separately from the stored flag.
`enforce` keeps FI required after disable; `off` suspends FI after enable.
`shadow` follows the stored flag, and also requires FI for communities inside
the `BUZZ_NIP_FI_ENFORCE_PERCENT` cohort; a stored disable does not take a
community out of the cohort, only lowering the percentage does. An enable
receipt remains pending even after local sweeps, since it cannot certify
fleet-wide connection closure. Required host caches can over-restrict for their
remaining one-second lease after disable. When the effective policy becomes
optional, a racing sweep may close one last non-FI socket; it can reconnect
under optional policy. A community inside the cohort, or any community under
global `enforce`, stays required: its non-FI sockets keep closing on
revalidation, and reconnects still need FI. FI-admitted sockets retain their
finite deadline. Re-enable repeats the optional-lease drain and existing
periodic revalidation.

The old `nip-fi-upgrade` command and endpoint are removed. Requests to that
route now return 404. Recover historical receipts with
`buzz operator nip-fi-policy status --operation-id <uuid>`; their original null CAS preconditions remain visible. Never
reuse a historical operation UUID for a new intent.
