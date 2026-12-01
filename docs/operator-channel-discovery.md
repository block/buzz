# Checking and repairing channel discovery

Canonical channels and active memberships live in PostgreSQL. Clients also need
three relay-signed discovery events: kind 39000 (metadata), 39001 (admins), and
39002 (members). A channel row or metadata event alone is not proof of complete
publication. In particular, discovery may fail while both participants retain
valid DM membership.

## Why a partial publication can persist

The serving publisher writes those three coordinates in separate transactions.
An interruption or a failed later write can leave a committed prefix. A repair
that tests only for metadata mistakes that prefix for a complete publication;
a recent-channel sweep also cannot establish the health of older channels.
This describes a failure mechanism in the code, not proof of the cause of any
particular outage. Establish incident causality from retained database, error,
and deployment evidence before attributing one.

The explicit `buzz-admin reconcile-channels --check` and `--repair-missing`
modes check **all three coordinates authored by the expected relay**, in one
configured community, without a creation-time cutoff.
It uses the writer connection, not a possibly lagging read replica. It neither
changes membership nor infers participants from a DM name or old events.
Intentional removals remain removed.

## Read-only inventory

Set `DATABASE_URL` to the intended database and `RELAY_URL` to the community's
mapped relay URL (including its non-default port). Use the exact relay public
key advertised for that community, not a freshly generated key:

```bash
buzz-admin reconcile-channels --check --relay-pubkey "$RELAY_PUBKEY" --limit 100
```

`--check` is read-only, including with `--channel UUID`. The signing key is not
needed for a check. Always pass the mode explicitly: an invocation without
`--check` or `--repair-missing` retains the older **writing** behavior. When a signing key is supplied through `--relay-key` or
`BUZZ_RELAY_PRIVATE_KEY`, its public key must match `--relay-pubkey` if both are
provided. Missing identity is an error in the completeness modes; they never
generate a key.
Keep signing keys in your existing secret delivery mechanism, not shell history.

Output is one JSON document:

- `relay_pubkey`: identity actually checked;
- `channels`: channel UUID, `missing_before`, `written`, and `missing_after`;
- `next_after`: exclusive UUID cursor for the next page, or `null` at the end.

Exit 0 means this page is complete; exit 6 means at least one coordinate remains
missing; other nonzero exits mean the check/repair failed. A read error is never
reported as absence. Each invocation checks at most `--limit` channels (default
100, range 1–1000), with `--timeout-seconds` bounding its entire runtime (default
60, range 1–3600). A healthy first page does **not** attest the whole community.
Follow `next_after` using `--after UUID` until null. UUID ordering includes old
and archived channels; deleted channels are excluded. `--channel` and `--after`
are mutually exclusive. Unknown/cross-community targets fail without writes.

## Explicit repair

First retain the check report and confirm the community and relay identity.
Then, with the configured relay signing key available:

```bash
buzz-admin reconcile-channels --channel "$CHANNEL_ID" --repair-missing
# Or an explicitly bounded historical page:
buzz-admin reconcile-channels --repair-missing --limit 100 --after "$CURSOR"
```

Before any page can write, repair refuses an unrecognized key when that key
has no live kind 39000 in the community but another author does. This prevents a
mistyped key from publishing a second discovery set across healthy channels,
which can also block account cleanup under the real relay key. A completely
empty discovery store can still be bootstrapped. This is a consistency guard,
not independent proof of relay ownership: verify the advertised key out of band.

`--allow-unrecognized-relay-key` is an explicit, repair-only escape hatch for
verified recovery when stored authorship is misleading. Do not use it to bypass
a suspected key typo. It can create conflicting-author records and block account
cleanup; it does not rotate keys or remove conflicting old events. Key rotation
requires its own reviewed cleanup plan. The legacy invocations below retain
their previous behavior and do not acquire this new guard.

Repair only creates missing coordinates. It rechecks absence **inside the same
coordinate/membership locks used by serving publishers**, then signs from the
canonical state captured there. It preserves healthy metadata/admin/member heads
and takes active membership from the database, including every member and role.
Concurrent repairs converge; an already healthy page has an empty `written`
array and no event writes. No live fan-out is promised by this database-side
operator tool: reconnect or reopen the affected clients and verify their reads.

Repairs commit per coordinate, not per page. On failure or timeout, rerun the
**same** page; do not advance its cursor. Earlier successful writes remain valid
and are skipped on retry. Inspect persistent errors rather than force-retrying:
for example, a malformed existing coordinate or a configured replica timestamp
floor may require separate investigation. This is a presence check, not an audit
of signatures, complete tag contents, stale state, or historical signing-key
rotations. A wrong expected public key can make all channels appear incomplete;
validate the identity before enabling writes, even when the consistency guard
allows it.

## Legacy compatibility

Existing invocations remain unchanged:

```bash
buzz-admin reconcile-channels                         # legacy metadata backfill
buzz-admin reconcile-channels --channel "$CHANNEL_ID"  # legacy roster republish
```

These **write**, retain their existing text output, and do not provide the new
completeness report, pagination, deadline or exit-6 contract. The legacy sweep
uses a newest-1000 listing and tests metadata only. The legacy targeted path
republishes only kind 39002 and preserves metadata/admin events. Use the explicit
new completeness modes for historical investigation and missing-only repair.
New completeness-only flags (`--limit`, `--after`, `--relay-pubkey`, and
`--timeout-seconds`) require `--check` or `--repair-missing`; the key-guard
override specifically requires `--repair-missing`. A misspelled or
omitted mode cannot accidentally invoke the legacy writer.

## Recurrence detection

Measure a representative full inventory and inspect its query plans before
choosing a cadence or page budget: presence probes currently visit monthly event
partitions, and a 90,000-channel community needs about 900 default-sized pages.
Do not infer production cost from a small synthetic run. Then schedule a
**read-only full inventory**, using your operator scheduler and a read-only
database principal, on a measured cadence appropriate to your recovery target
and after disruptions. For each configured community:

1. Start without a cursor, set a scheduler deadline and a maximum page count
   appropriate to that community, and save each JSON page in restricted retained
   logs/artifacts. Channel UUIDs can still be sensitive operational metadata.
2. Exit 6 must alert an operator with the saved report; keep paging so one
   incomplete channel does not hide the rest. Any other nonzero exit, timeout,
   exhausted page budget, missing result, or failed scheduled run must also alert
   as **inventory incomplete**, not green.
3. Follow `next_after` until null and retain evidence of completion. Start the
   next scheduled run from the beginning, not the previous run's final cursor.
   Pagination is not a database-wide snapshot: concurrent creation can land
   behind a cursor and will be checked on the next full run.
4. Repairs require a separate explicit operator decision. Rerun verification
   afterward and check affected clients can discover participants and exchange
   messages in both directions. Never log private message contents in the
   incident artifact.

The detector is deliberately independent of opportunistic reopen repair or a
recent startup sweep. These new modes need a newly built admin binary; operators
who run buzz-admin inside the relay container must publish the updated image
before using them. An inventory then requires no production data writes. This
change does not make the serving three-event publish
atomic or claim to prevent every partial publication; scheduling and alert
routing remain operator responsibilities.

## Synthetic local verification and human check

Use a disposable local relay/database, not shared development data. Build the
three binaries from the same checkout, start the relay as described in
[TESTING.md](../TESTING.md), and run:

```bash
export BUZZ_SYNTHETIC_DISCOVERY_TEST=1
export BUZZ_RELAY_URL=http://localhost:3030 RELAY_URL=ws://localhost:3030
# DATABASE_URL and BUZZ_RELAY_PRIVATE_KEY must describe this disposable relay.
scripts/e2e-channel-discovery-repair.sh
```

The script defaults to `target/release`; set `BUZZ_TEST_BIN_DIR` to the absolute
`target/debug` directory if using debug builds. It refuses non-loopback URLs,
creates fresh synthetic identities and a DM, ages the channel by 30 days, and
deletes two discovery coordinates. A pass proves missing-only recovery,
participant discovery for both identities, bidirectional message acceptance and
reads, unchanged healthy metadata, and no discovery writes on either healthy
reopen or a second repair. It leaves synthetic data for inspection; discard the
isolated database when finished.

For the human gate, run this script yourself against a disposable relay and
confirm the PASS result, then optionally open the recovered DM with both test
identities in local clients. Human confirmation and review are still required
before changing a draft PR to ready. The PostgreSQL command regression lives in
`crates/buzz-admin/tests/postgres_channel_discovery.rs` and is discovered by the
`postgres-ci` lane; it is not part of infrastructure-free unit tests.
