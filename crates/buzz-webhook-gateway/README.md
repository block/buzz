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
