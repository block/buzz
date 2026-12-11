# Company directory profiles

The optional top-level NIP-FI JWT `directory` object contains company-asserted
fields. It is parsed independently of `nostr_public_profile`; malformed fields
never affect verified names, admission, or capabilities. Agents and OAuth client
subjects do not publish directory profiles. The kind:30382 parser and event shape
are unchanged.

## Publication policy and privacy

Directory data is community-readable, including by agents and guests with access
to the community. An allowlist is a publication decision, not a UI visibility
setting. Do not allow sensitive fields on the assumption that a client hides them.

Each issuer entry in `BUZZ_NIP_FI_ISSUERS` accepts:

```json
{
  "directory_fields": ["title", "department", "manager", "location"],
  "directory_community_fields": {
    "engineering.example.org": ["title", "department", "manager"],
    "public.example.org": []
  }
}
```

These are additions to the existing complete issuer configuration, not a complete
issuer entry. `directory_fields` defaults to empty. With no community map it is
the issuer's deployment-wide allowlist. A **nonempty** `directory_community_fields`
map overrides it: only the exact canonical community hosts listed in that map may
publish, using their own allowlists; unlisted hosts publish nothing. Use that map
when communities sharing an issuer need different privacy policies. Issuer
binding authorization still applies independently. `m`, `p`, and `d` are not
allowlist fields. An invalid vocabulary name fails startup.

Publication requires enforced NIP-FI and a configured stable relay signing key,
but the directory event itself does not require public-name publication. Manager
resolution and staging seed DO require existing same-issuer kind:30382 heads
(`public_profile` plus a valid public issuer label). Empty fields in a real claim
remove a previous directory event. An off-by-default issuer/host starts no task,
opens no DB transaction, and acquires no locks. Clearing an allowlist stops new
admission writes immediately after the new configuration is active; use operator
cleanup to purge stored events. Enabled empty claims keep
an ordering tombstone, preventing an older background completion restoring data.

NIP-11 advertises the host-authorized union of fields, independently of
`public_profile`, when nonempty:

```json
{"federated_identity":{"directory":{"kind":30624,"fields":["department","manager","title"]}}}
```

The union describes what a client can render; it does not grant another issuer
permission to publish those fields.

## Wire contract

`KIND_DIRECTORY_PROFILE` in `buzz-core/src/kind.rs` is the kind-number authority
(currently 30624, outside NIP-85). Clients cannot submit this kind, including via
the HTTP event bridge, and cannot delete it with kind:5.

The event is relay-signed, addressable, has exactly one `d` tag containing the
subject's lowercase hex pubkey, and empty `content`. Each field is a two-element
tag, at most once. `m` is a resolved manager pubkey, **never** a `p` tag. The total
serialized signed event is strictly less than 4096 bytes; deterministic field
ordering and per-field overflow drops enforce this bound. Overflow is counted,
and a manager pubkey is never emitted without its `manager` username.

| Field | Validation |
| --- | --- |
| `title`, `department`, `location` | NFC text, 1–128 Unicode scalars |
| `function` | NFC text, 1–64 scalars |
| `org_path` | NFC text, 1–512 scalars; nonempty segments joined by exact ` › ` |
| `manager` | Existing `valid_username` rules |
| `remote` | String `true` or `false`; JSON booleans tolerated and normalized |
| `geo` | `lat,lon`, optional minus only, plain digits, at most two fractional digits, absolute bounds 90/180 |
| `email` | Single `@`, nonempty whitespace-free parts, local ≤64 bytes and total ≤254 bytes |
| `start_date` | Valid calendar `YYYY-MM-DD` |
| `x-<company>-<name>` | Key matches `^x-[a-z0-9]+-[a-z0-9]+(?:-[a-z0-9]+)*$`; NFC text ≤128 scalars |

Text has the public-name Unicode-category and edge-whitespace restrictions, but
uses the field's own scalar cap. One invalid field drops only itself. Metric
labels never contain arbitrary input keys or values.

`manager` resolves through current `nip_fi_profile_heads` with the same issuer
and community, ordered by assertion verification issuance time descending, then
pubkey ascending. An index supports this lookup. Multiple matches are counted as
ambiguous; the deterministic first eligible key wins. Deletion-fenced/revoked
heads are excluded. If no match exists, preserve `manager` without `m` and retry
on the report's next connection. `{kinds:[30624], "#m":["<pubkey>"]}` is pushed
into exact positional SQL tag matching before `LIMIT`, including COUNT reads.

## Lifecycle and durability

Directory state has its own `nip_fi_directory_heads` provenance, ordering and
revocation watermark; it never relies on retracting a historical kind:30382.
Same-issuer assertion ordering and cross-issuer admission ordering reject older
completions. Publication takes the disconnect target's shared lock and checks
retained revocation evidence in the database. A database-clock, 60-second
publication deadline in that same statement snapshot also fences delayed *first*
publications after disconnect evidence has been garbage-collected. A delayed
optional projection is skipped and retried at the next admission.

Enforced disconnect acceptance attempts an immediate bounded directory sweep.
The leader retries a bounded sweep every 15 seconds, including after a crash or
Redis loss. Failures retain their durable disconnect dependency; pruning cannot
remove a disconnect while an affected directory head remains. Deletion of a
projection retains a revocation watermark so old completions cannot restore it.
A newer assertion above a cutoff revocation remains eligible. The existing
command/replay garbage-collection cadence remains ten minutes.

Account deletion's profile stage deletes the subject's own directory events and
head. It also re-signs reports' events without `m`, preserving their manager
username and other fields. This requires the established relay key and is checked
before any mutations. The existing preview/fingerprint, batch, ownership and
community admission guards apply. Human deletion fences are checked under shared
identity locks both for a subject and a resolved manager. Community deletion
purges the new table through its normal catalog.

Superseded directory values are hard-removed rather than retained in soft-deleted
event history. Missed broadcasts are recovered by reading the authoritative
stored event. Deletions are intentionally silent in v1: absence on a fresh scoped
directory query means removed, and clients MUST clear their cached projection on
that absence rather than retaining stale fields. There is no live tombstone or
kind:5 notification contract yet. This does not erase previously downloaded
client caches; clients must refetch on reconnect/invalidation.

## Allowlist changes and rollback

The migration is additive expand/deploy only: no data rewrite, trigger, function
or foreign key. Both desired-state schema and embedded migrations declare the
same table/index. Existing populated profile tables can auto-migrate within the
index build's one-second lock / thirty-second statement budgets. Large operators
with auto-migration off may prebuild the exact lookup index concurrently; the
migration validates its definition and flags.

Apply schema first. Keep directory allowlists empty until **all** relay writers
and community/account deletion executors run a release listing the new table.
Drain old deletion workers before enabling publication. Old binaries ignore the
new table and would not erase rows created by new writers.

For rollback or removal of fields:

1. Stop upstream directory claim emission when rolling back the feature.
2. Install the reduced/empty allowlist by updating `BUZZ_NIP_FI_ISSUERS` and
   redeploying the relay (this is env configuration, not a live toggle). Drain
   old writers so no old policy can republish removed fields. Shutdown/redeploy
   duration is therefore part of the time to disable publication.
3. Run cleanup with the established relay signing key and the intended
   `RELAY_URL`, `DATABASE_URL`, and `REDIS_URL`:

```bash
# Keep only title and department for one issuer in RELAY_URL's community.
buzz-admin directory cleanup --issuer https://issuer.example.org \
  --fields title,department
# Continue from the printed exclusive subject cursor, at most 100 per batch.
buzz-admin directory cleanup --issuer https://issuer.example.org \
  --fields title,department --after '<cursor>'
# Empty fields purges this issuer's directory events.
buzz-admin directory cleanup --issuer https://issuer.example.org --purge
```

Repeat with the returned `after` until `scanned=0` / `complete=true`. A failed
batch rolls back and can be retried at the same cursor. Start at the empty cursor
for each new policy. The command refuses to replace an event signed by another
key. Complete cleanup before rolling relay binaries back; clearing the allowlist
alone does not remove stored data. Query kind 30624 to validate the resulting
fields or absence. Stored subject/issuer ordering tombstones are removed by
account/community deletion, not by an allowlist-only rollback.

## Isolated staging data

This intentionally has no operator push API. On an isolated test community only,
with an existing verified subject from the specified issuer:

```bash
BUZZ_DIRECTORY_TEST_SEED=true buzz-admin directory seed \
  --acknowledge-test-data --issuer https://issuer.example.org \
  --pubkey '<test-subject-pubkey>' \
  --fields-json '{"title":"Synthetic engineer","manager":"alice","remote":"false"}'
```

A bare `directory cleanup` without either `--fields` or `--purge` is rejected.

The explicit environment gate and acknowledgement are both required. Never set
the gate in production. This command is a synthetic-data bypass of the configured
allowlist, not the phase-two push endpoint. It still validates each field,
requires membership, checks issuer profile provenance, resolves managers, bounds
the event and enforces revocation/deletion fences. Clean it up with the command
above (using `--purge`). A seeded head records synthetic provenance: **claimless
reconnects preserve it**. A real `directory` claim (including an explicitly empty
object) replaces that provenance, even if its signed issuance predates the seed
but the connection is newer. Revocation, account/community deletion and operator
cleanup still remove seeded events normally. Outside this seed exception,
claimless admissions clear existing directory state: every mint path for an
enabled issuer must consistently carry `directory`, or clients may flap fields.

Before enabling upstream directory emission, exercise a real JWT WebSocket login
on staging with the intended issuer/community allowlist. Verify allowlist drops,
identity-name preservation, manager resolution and revocation. Synthetic seed or
dev-mode HTTP checks do not satisfy this gate. Human sign-off on the new NIP-FI
privacy exception is required before marking the PR ready.

## Metrics and validation

- `buzz_directory_claims_received_total`
- `buzz_directory_allowlist_drops_total`
- `buzz_directory_validation_rejected_total{field}` (bounded vocabulary labels,
  plus `claim`, `unknown`, `extension`, `event_size`)
- `buzz_directory_events_published_total`, `buzz_directory_events_deleted_total`
- `buzz_directory_manager_lookup_total{outcome="matched|no_match|ambiguous"}`
- Separate publication/broadcast failure counters

Existing `buzz_verified_profile_total` emission sites and outcomes are unchanged.
Alert on rejection/unmatched-manager changes after IdP mappings change. Unit and
Postgres tests cover independent claim parsing, field formats, event bounds,
ordering, manager resolution, SQL `LIMIT`, revocation/GC, deletion and cleanup.
NIP-11 tests cover host isolation and independence from public-name policy.

`buzz users` directory rendering is a separate follow-up. Name search remains
identity-only; team/title search and an operator push API are not part of v1.
