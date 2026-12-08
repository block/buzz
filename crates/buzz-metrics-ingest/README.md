# buzz-metrics-ingest

Experimental standalone intake for the opt-in Buzz metrics plugin. Accepts a
strict redacted JSON schema over NIP-98 authenticated HTTP and forwards records
to an operator-controlled OTLP/HTTP logs collector. It is not a conversation
API, a relay database, a durable queue or an analytics backend.

Read the **[operator guide](../../docs/metrics-ingest.md)** before deploying. It
covers the complete configuration, schema, native plugin grant, proxy policy,
local versus shared replay guarantees, collector behavior and privacy limits.
A complete [schema-v1 fixture](fixtures/schema-v1.json) accompanies the executable
allowlist in [`src/schema.rs`](src/schema.rs).

## Quick start

```sh
cargo build --locked --release -p buzz-metrics-ingest
PUBLIC_BASE_URL=https://otel.example.org \
OTEL_COLLECTOR_ENDPOINT=http://127.0.0.1:4318 \
LISTEN_ADDR=127.0.0.1:8080 \
INTERNAL_LISTEN_ADDR=127.0.0.1:8081 \
./target/release/buzz-metrics-ingest
```

Terminate TLS at a reverse proxy for the configured public origin. Publicly
allow only `POST /v1/metrics`; do not expose operations routes or log auth/body
content at the edge. For a shared port, explicitly set `INTERNAL_LISTEN_ADDR`
equal to `LISTEN_ADDR` and enforce that path allowlist in the proxy/network
policy. Omitted internal address leaves those routes off.

`REDIS_URL` is optional. Unset means bounded **per-process**, ephemeral replay
and quota state, not fleet-wide freshness. Multiple replicas and restarts can
admit duplicate proofs; see the operator guide. Configuring Redis enables shared
atomic replay/quotas and fails closed on failure, without local fallback. Do
not allow Redis to evict unexpired replay markers.

Clients send `{ "schema": 1, "records": [...] }`, at most 25 records / 256 KiB,
with an `Authorization: Nostr <base64 event>` proof. The event must sign kind
27235, the exact configured public origin + request path/query, method `POST`,
and SHA-256 of the raw body bytes. The event ID is replay-protected over the
verifier's clock window. A native plugin must declare the origin in both
`networkOrigins` and `nip98Origins` and opt into `auth: "nip98"`; no private key
belongs in plugin JavaScript.

The collector base URL gets `/v1/logs` appended. A 202 response acknowledges the
collector's successful response, not durable delivery. Collector failures and
uncertain outcomes are errors; there are no automatic retries or local outbox.
Signer keys, IPs, auth events and raw requests are not collector attributes,
record enrichment or application logs. Client measurements remain untrusted.

## Test and image

```sh
cargo test --locked -p buzz-metrics-ingest
REDIS_URL=redis://127.0.0.1:6379 \
  cargo test --locked -p buzz-metrics-ingest -- --include-ignored
cargo clippy --locked -p buzz-metrics-ingest --all-targets --all-features -- -D warnings
```

The default test run discovers but skips the real-Redis tests. `--include-ignored`
runs them too; the image workflow uses that whole-package command with Redis,
without a name filter that could silently stop matching after a rename.

[`Dockerfile.metrics-ingest`](../../Dockerfile.metrics-ingest) builds a non-root
image. The native AMD64/ARM64 workflow publishes
`ghcr.io/block/buzz-metrics-ingest` on configured publication triggers, never on
pull requests. Verify the published digest and exercise the real TLS proxy and
collector before enabling exports; neither a source PR nor unit tests establish
production ingestion or image availability.
