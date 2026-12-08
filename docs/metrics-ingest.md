# Metrics ingest (experimental)

`buzz-metrics-ingest` is an optional, standalone HTTP accessory for the public
[Buzz metrics plugin draft](https://github.com/block/buzz-plugins/pull/19).
It accepts redacted schema-v1 records authenticated with NIP-98, validates the
entire batch, and synchronously forwards it as OTLP/HTTP JSON **logs** to an
operator's collector. It does not write relay events or conversation history,
store a local outbox, or provide an analytics database. No particular hosting
provider or observability backend is required.

The metrics plugin remains off and local-only by default. Running this service
does not enable collection or grant any plugin access to it.

## Build and run

```sh
cargo build --locked --release -p buzz-metrics-ingest
PUBLIC_BASE_URL=https://otel.example.org \
OTEL_COLLECTOR_ENDPOINT=http://127.0.0.1:4318 \
LISTEN_ADDR=127.0.0.1:8080 \
INTERNAL_LISTEN_ADDR=127.0.0.1:8081 \
./target/release/buzz-metrics-ingest
```

The collector endpoint is a **base URL**; `/v1/logs` is appended (for example,
`http://127.0.0.1:4318/v1/logs`). Configure an OTLP HTTP receiver and a logs
pipeline in the collector. No request Authorization header, signer key, peer
address or proxy header is forwarded to it. TLS is required at the public edge;
the service's listeners speak HTTP and belong behind a TLS reverse proxy.

Container builds use `Dockerfile.metrics-ingest`. The image workflow builds on
native AMD64 and ARM64 runners; pull requests build and test without publishing.
Main, `metrics-ingest-v*` tags and explicit workflow dispatches publish a
multi-architecture image at `ghcr.io/block/buzz-metrics-ingest` (overridable by
the repository's `GHCR_METRICS_INGEST_IMAGE` variable). Prefer a verified image
digest in deployment configuration. The first GHCR publication may be private
until an organization administrator changes package visibility to public. A
source PR is not evidence that an image has been published.

## Configuration

| Variable | Meaning / default |
| --- | --- |
| `PUBLIC_BASE_URL` | Required exact canonical **HTTPS origin**, e.g. `https://otel.example.org`. No path, trailing slash, credentials, query, wildcard or fragment. This is the only authority for reconstructing signed URLs. |
| `OTEL_COLLECTOR_ENDPOINT` | Required HTTP(S) collector base URL, optionally with a path prefix. No credentials, query or fragment. `/v1/logs` is appended. |
| `LISTEN_ADDR` | Ingest listener, default `0.0.0.0:8080`. |
| `INTERNAL_LISTEN_ADDR` | Optional health/metrics listener. Omitted: internal routes are **off**. A different address isolates them. Exactly equal to `LISTEN_ADDR`: explicitly opt in to sharing that listener. |
| `REDIS_URL` | Optional `redis://` or `rediss://` URL. Unset: bounded, ephemeral **per-process** admission. Set: shared Redis replay/quotas; connection failure aborts startup and runtime errors fail closed, never fall back to local mode. |
| `LOCAL_MAX_ENTRIES` | Maximum entries in each local quota/replay cache, default 50000, range 1–1000000. Full caches reject new admissions instead of evicting live markers. |
| `GLOBAL_REQUESTS_PER_MINUTE` | Deployment-wide with Redis / per-process without it; default 10000, max 1000000. Bounds identity/IP key creation as well as work. |
| `IP_REQUESTS_PER_MINUTE` | Default 120, max 100000. |
| `PUBKEY_REQUESTS_PER_MINUTE` | Default 60, max 10000. |
| `MAX_CONCURRENT_REQUESTS` | In-flight handler cap, default 32, max 256. Excess traffic receives 503. |
| `TRUSTED_PROXY_CIDRS` | Optional comma-separated proxy networks, at most 32. Default trusts no forwarded client IP. |

Limits must be positive integers. A request has a ten-second total handler
budget; collector connections have a two-second connect and five-second request
budget. The service logs its admission mode at startup, not its secret config.
On SIGINT/SIGTERM it drains for at most twelve seconds. Use a longer termination
grace period at the orchestrator and stop routing new traffic before stopping it.

### Replay and rate-limit guarantees

NIP-98 admits timestamps within ±120 seconds. Markers live for at least 250
seconds: both inclusive sides of the window plus the shared verifier's nine-second
pairwise clock budget. Keep hosts time-synchronized. Keys are claimed atomically
**after signature verification** and before forwarding. Repeated proofs return
409, including proofs whose prior collector outcome is unknown. A client emits
a fresh nonce for distinct operations; nonce is part of the signed event ID.

With `REDIS_URL`, all replicas must use the same Redis and public origin. Use a
dedicated, appropriately sized **single-endpoint Redis deployment (not Redis
Cluster mode)** with **no eviction of unexpired markers** (`maxmemory-policy noeviction`) and ACL permissions for the
rate-limit script and replay operations. Redis failure is not permission to
accept requests. Size for peak accepted traffic over the entire 250-second
window and monitor memory/errors. IP and global request quota are reserved together: an exhausted IP cannot spend
other clients' global budget, and a full global budget does not create new IP
buckets. Quotas use fixed sixty-second windows; bursts near a boundary can
approach twice the nominal window limit.

Without Redis, markers and quotas exist **only in one process**. N replicas can
accept a captured proof up to N times, and restart clears the cache while the
proof may still be time-valid. Quotas likewise multiply by replicas. Edge rate
limiting does not turn local replay detection into a global guarantee. Local
mode is appropriate only when these analytics duplication/loss limits are
acceptable. No unexpired local replay marker is evicted to admit another one;
full caches return an admission error until entries expire. Size local capacity
against accepted traffic over 250 seconds, not just concurrent requests.

## NIP-98 wire contract

`POST /v1/metrics` accepts `Content-Type: application/json` with a raw body no
larger than **256 KiB**:

```json
{"schema":1,"records":[{"schema":1,"type":"request_count","level":1,"app_version":"1.0.0","operation":"search","outcome":"ok","count":1}]}
```

Send `Authorization: Nostr <base64(JSON-event)>`. The kind-27235 event must have a
valid Schnorr signature/ID, a current `created_at`, and exactly one two-element
`u`, `method` and `payload` tag:

- `u`: the **exact** `PUBLIC_BASE_URL` followed by the received path and query.
  Queries, when used, are signed too; a proof for `?batch=one` cannot authorize
  `?batch=two`. Neither `Host`, `Forwarded`, `X-Forwarded-Host` nor
  `X-Forwarded-Proto` chooses the expected origin.
- `method`: exactly `POST`.
- `payload`: lowercase hex SHA-256 of the **raw UTF-8 bytes actually sent**,
  always required, even for an empty body. Do not parse/reformat JSON between
  signing and sending. A well-signed empty body still fails the batch schema.
- A `nonce` tag is allowed and the native client includes it. Replay protection
  claims the verified **event ID**, not a mutable nonce string alone.

The shared auth verifier also checks cardinality, digest format and skew. This
consumer additionally requires exact URL spelling and payload presence rather
than using the verifier's looser behavior for other HTTP surfaces. Malformed or
forged proofs never consume a replay marker. Auth/header decoding is bounded;
compressed request bodies are not accepted. Request bodies, auth events and
validation errors containing caller data are never application diagnostics.

NIP-98 proves possession of a key, **not** community membership, a genuine client
binary or truthful telemetry. By default any valid Nostr key can submit within
the configured limits. Keys are cheap; per-pubkey quotas alone do not prevent
Sybil abuse. Apply edge quotas and, where needed, operator admission policy.

## Schema v1 and privacy

The complete executable allowlist is in
[`schema.rs`](../crates/buzz-metrics-ingest/src/schema.rs); a batch containing all
supported shapes is in
[`fixtures/schema-v1.json`](../crates/buzz-metrics-ingest/fixtures/schema-v1.json).
There are at most 25 records per batch. Unknown fields at any supported nesting
level, raw `queryText`, unsupported enum values, invalid IDs/origins, invalid
counts and inconsistent level-specific fields are rejected, not forwarded.

| Record | Level | Allowed content |
| --- | --- | --- |
| `request_count` | 1 | Fixed operation/outcome vocabulary and aggregate count. No identity, individual timing or order. |
| `request` | 2 | Canonical community origin, fixed operation/priority/outcome, bounded duration/bytes, optional valid plugin traceparent. |
| `ui` | 2 | Canonical community origin, fixed channel-open operation, click/keyboard, duration and outcome. |
| `search_session` | 1 or 2 | Counts, navigation-session flag, close reason and bounded group/position buckets. Only level 2 permits session ID and linked-record count/truncation metadata. |
| `search_query` | 2 | UUID session/query IDs, attempt/sequence, scope/outcome/relation, prior-query relation and text **shape** (counts/booleans/operator names), never text or filter values. |
| `search_click` | 2 | Session/query IDs, attempt/sequence, fixed kind/group/source, position, optional message event ID/relay rank or non-message placement flag. No labels or arbitrary result keys. |

Every record has `schema`, `type`, `level`, and a bounded app-version token.
Identifier validation is grammatical, not proof of what an identifier denotes.
An allowlist rejects accidental raw fields; it cannot detect deliberate covert
encoding by a hostile producer. Treat all client measurements as untrusted.

Signer keys and client IPs are used only for admission, never record enrichment.
OTLP resource/scope attributes and operational metric labels are fixed constants.
Community/app-version strings and linked IDs stay in validated log **bodies**;
**do not promote them to metric labels or unbounded indexed dimensions** in the
collector/backend. Collector configuration, retention and access controls remain
operator responsibilities. Linked records and community origins can still be
sensitive; choose retention and privacy policy accordingly.

## Collector behavior and delivery limits

Each validated record becomes an OTLP log with a JSON string body under the
`buzz.client.metrics` scope and `service.name=buzz-metrics-ingest`. The receipt
clock supplies timestamps. A valid request traceparent also supplies OTLP
`traceId`/`spanId`; it does not request server sampling. There is no signer,
source IP, caller header or raw request attached to that log.

The service responds 202 only after the collector returns a successful HTTP
response with either an empty body or a valid OTLP JSON acknowledgement with no
rejected records. Unknown JSON acknowledgement fields are ignored for forward
compatibility; a nonempty malformed body (including an HTML sign-in page) still
fails. Redirects, 5xx, oversized replies, partial rejection and timeouts are failures.
There is no background outbox or automatic retry. A timeout may happen after a
collector accepted data: the client sees an uncertain outcome and the proof is
still consumed. The opt-in plugin drops failed batches rather than silently
re-exporting them. This is not a durable delivery service or an exactly-once
analytics guarantee.

## Reverse proxy and operations routes

- Route **only `POST /v1/metrics`** to the public edge, preserving path/query and
  body bytes. Reject other methods/paths, oversized headers/bodies and excessive
  connections at the edge. Do not log request bodies or Authorization headers;
  avoid logging query strings or caller identity there too.
- Put `/healthz` and `/metrics` on a separate internal listener where possible.
  If explicitly sharing the ingest port, the reverse proxy/WAF and network policy
  must prevent external access to these paths. Omission does not enable them.
- `/healthz` is process liveness, not a promise the collector is reachable.
  `/metrics` exposes fixed-label counters and a latency histogram in OpenMetrics
  format. Watch admission-store/collector errors and rejected capacity.
- Only trust forwarded client IPs from known proxy CIDRs. The service walks a
  bounded `X-Forwarded-For` chain from right to left until an untrusted hop. Never
  trust all networks just to make a proxy work. An untrusted peer's forwarded
  headers do not change its quota key.

## Pair with the metrics plugin

Use a desktop host supporting native `auth: "nip98"`. A distributor declares the
exact ingest origin in **both** `host.networkOrigins` and `host.nip98Origins`,
rebuilds the plugin, and configures the endpoint
`https://otel.example.org/v1/metrics`. Keep the stock empty-origin/local-only
manifest if export is not wanted. The plugin must send `auth: "nip98"` through
`ctx.host.requestOnce`; ordinary network permission never grants signing.
The user separately enables collection/export and chooses its privacy level.
No signing key belongs in plugin JavaScript or configuration files.

## Validation and release checklist

```sh
cargo test --locked -p buzz-metrics-ingest
REDIS_URL=redis://127.0.0.1:6379 \
  cargo test --locked -p buzz-metrics-ingest -- --include-ignored
cargo clippy --locked -p buzz-metrics-ingest --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
```

The real-Redis tests are discoverable in the default test graph but ignored by
the ordinary unit run. The image workflow explicitly runs the entire package
with `--include-ignored` against its Redis service; no test-name filter can
silently skip those witnesses after a rename. Before enabling production export, exercise a signed upload
through the actual TLS proxy and collector, verify URL/body/replay failures,
check the chosen local/shared admission guarantee, and validate both image
architectures. Do not infer this operator acceptance or an image publication
from a source PR's unit results.
