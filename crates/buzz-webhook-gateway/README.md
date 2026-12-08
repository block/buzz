# Buzz webhook gateway

Set `DATABASE_URL` to an existing PostgreSQL database and start the gateway
with `cargo run -p buzz-webhook-gateway`. The gateway connects before accepting
HTTP requests. An empty database is sufficient.

Health probes use the private listener, which defaults to `0.0.0.0:8081`.
Set `BUZZ_WEBHOOK_PRIVATE_ADDR` to override it.

| Probe | Response |
| --- | --- |
| `GET /_liveness` | HTTP 200 with `{"status":"alive"}` while the process is serving. |
| `GET /_readiness` | HTTP 200 with `{"status":"ready"}` when PostgreSQL answers within one second. During shutdown or a database failure, returns HTTP 503 with `{"error":"not_ready"}`. |

The public listener (`BUZZ_WEBHOOK_LISTEN_ADDR`, default `0.0.0.0:8080`) is
reserved for future webhook routes.

## Container image

From the repository root, build the image and run its PostgreSQL smoke test.

```sh
docker build -f Dockerfile.webhook-gateway -t buzz-webhook-gateway:local .
scripts/smoke-webhook-gateway-image.sh buzz-webhook-gateway:local
```

The Webhook gateway image workflow builds and tests Linux amd64 and arm64 images.
On relevant pushes to `main`, it publishes them together as
`ghcr.io/block/buzz-webhook-gateway:sha-<full-commit>`. The workflow summary
includes the multi-architecture digest for pinning a deployment.

## Channel subscriptions

Channels opt in to an integration by publishing a `webhook.subscription`
artifact (kind 45010) whose content holds a CEL filter over the delivered event
and payload, and optionally a CEL transform. `channel_subscriptions` keeps one
authenticated relay WebSocket session per community and posting identity,
syncs the artifacts of the channels that identity belongs to through NIP-AR,
applies live changes, and publishes a compiled rule snapshot for fan-out.
Idle sessions close after thirty minutes and every session resyncs every
fifteen minutes.
