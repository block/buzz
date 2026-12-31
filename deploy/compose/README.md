# Buzz Docker Compose deployment

This is the single-node/VPS deployment bundle. It is intentionally separate from
the root `docker-compose.yml`, which remains local development infrastructure.

## Quick start

```bash
cd deploy/compose
cp .env.example .env
$EDITOR .env       # replace every CHANGE_ME value
./run.sh start
```

For a public VPS with automatic Let's Encrypt certificates:

```bash
cd deploy/compose
BUZZ_COMPOSE_TLS=true ./run.sh start
```

The bootstrap script should eventually replace manual `.env` editing for normal
users. It is responsible for generating stable secrets and, optionally, an owner
keypair.

## Upgrade

Compose defaults to the exact relay release `ghcr.io/block/buzz:0.5.0`.
A `BUZZ_IMAGE` already set in `.env` takes precedence over that default.
To upgrade to a newer release, set `BUZZ_IMAGE` in `.env` to its exact relay
image tag, then run `./run.sh upgrade`. For rolling test builds, set
`BUZZ_IMAGE=ghcr.io/block/buzz:main`.

**From relay 0.3.0:** upgrade to 0.4.0 first, and do not start with
`./run.sh upgrade`. Stop the relay and back up the database, then follow the
steps in
[the 0.4.0 release notes](https://github.com/block/buzz/blob/relay-v0.4.0/crates/buzz-relay/CHANGELOG.md#before-you-upgrade-from-030).
Some databases need one stop at an earlier image. If `.env` does not set
`BUZZ_IMAGE`, set it to `ghcr.io/block/buzz:0.3.0` until you are ready, then to
`ghcr.io/block/buzz:0.4.0` for that upgrade.

**From relay 0.4.0 to 0.5.0:** if this database ever ran a relay older than
0.3.0, run [the cleanup script from the 0.4.0 release notes](https://github.com/block/buzz/blob/relay-v0.4.0/crates/buzz-relay/CHANGELOG.md#after-you-upgrade-remove-reactions-and-edits-that-old-deletions-left-live)
once before you upgrade. It removes reactions and edits that were deleted back
then but are still live in the database. If you skip it, 0.5.0 can show them
again. See
[the 0.5.0 release notes](https://github.com/block/buzz/blob/relay-v0.5.0/crates/buzz-relay/CHANGELOG.md#relay-v050)
for what else changes.

## Production notes

- Every relay env var, with its default, is listed in
  [`docs/relay-settings.md`](../../docs/relay-settings.md).
- Requires Docker Compose v2.24.4 or newer; the TLS override uses Compose's
  `!reset` tag to remove the direct relay port when Caddy terminates HTTPS.
- Keep `BUZZ_RELAY_PRIVATE_KEY`, `BUZZ_GIT_HOOK_HMAC_SECRET`, database/Redis,
  and S3 secrets stable across restarts.
- `RELAY_OWNER_PUBKEY` is intentionally not prefixed with `BUZZ_`; it must be a
  64-character hex Nostr pubkey when closed relay mode is enabled.
- `BUZZ_AUTO_MIGRATE` is opt-in. Set `BUZZ_AUTO_MIGRATE=true` or run
  `buzz-admin migrate` before starting the relay when bootstrapping a fresh
  database. Auto-migration requires an image that includes embedded SQLx
  migrations.
- The stack uses Postgres, Redis, MinIO, and a git data volume because
  those are real Buzz dependencies today. Minimal mode can simplify this later.
- Mobile push remains off by default. To use the public gateway, keep the
  template's explicit `BUZZ_PUSH_GATEWAY_DELIVERY_URL` and set
  `BUZZ_PUSH_ENABLED=true`. To use another gateway, replace the exact HTTPS
  `/v1/deliveries/apns` URL before enabling push. Newer gateways and relays
  also accept the platform-neutral `/v1/deliveries` route; the template stays on
  `/v1/deliveries/apns` until the public gateway and a relay release both
  support it.
- The bundled Compose stack fixes the relay endpoint to `http://minio:9000` and
  `BUZZ_S3_ADDRESSING_STYLE=path`: Docker DNS resolves `minio`, not
  `<bucket>.minio`. It is not configurable for an external S3 provider through
  `.env`; use the Helm chart or a custom Compose configuration for providers
  such as new Railway Storage Buckets that require `virtual` addressing.

Run `./run.sh backup-hint` for the backup checklist.

Bundled object storage uses [Silo](https://silo.pgsty.com/download/), a maintained
MinIO fork, with matching `pgsty/silo` and `pgsty/mc` release images pinned by
multi-platform digest. Both images allow anonymous pulls and support Linux
amd64 and arm64; the upstream Quay MinIO images no longer allow anonymous pulls.
The existing `minio` names and `MINIO_*` settings remain compatible. Keep the
Helm and Compose pins aligned when upgrading, and run Buzz's
[object-store conformance probe](../../docs/git-on-object-storage.md#conformance-admitting-a-backend-for-a3)
against the new release before deploying it.

For an existing MinIO data volume, follow Silo's
[migration guide](https://silo.pgsty.com/compatibility/migration/) and take a
backup before upgrading. Replacing the container image upgrades the storage
server as well as changing its registry.

## Webhook gateway (optional)

[`buzz-webhook-gateway`](../../crates/buzz-webhook-gateway/README.md) turns
signed webhooks from GitHub, Buildkite, PagerDuty and similar sources into channel
messages. It is off by default: a plain `./run.sh start` starts none of it and
needs none of the settings below. When on, the relay advertises the gateway as
`webhook_gateway_api` in its NIP-11 document, which is how clients find it and show
the Webhooks page.

The gateway lives in `compose.webhooks.yml` and adds four things:

- `webhook-gateway-db-init` creates a separate database and a login with only
  data access in the bundled Postgres (kept in sync with `BUZZ_WEBHOOK_DB_PASSWORD`).
- `webhook-gateway-migrate` applies the schema with `--migrate-only`, as the Helm
  chart's migration Job does, and grants the login its table access.
- `webhook-gateway` serves deliveries and the owner API on port 8080 and
  its health endpoints on a private port. Its port is published on `127.0.0.1:8480`
  only.
- A `BUZZ_WEBHOOK_GATEWAY_API` value on the relay.

With `BUZZ_COMPOSE_TLS=true`, `compose.webhooks.caddy.yml` also gives Caddy a
route and certificate for the gateway's hostname. Without Caddy, put your own
HTTPS reverse proxy in front of `127.0.0.1:8480`; keep the Host header and
route `BUZZ_WEBHOOK_HOST` to it.

### Turn it on

1. Pick a DNS name for the gateway, such as `hooks.buzz.example.com`, and point
   it at this host next to `BUZZ_DOMAIN`. The relay only accepts an HTTPS
   origin for the gateway, so this needs TLS.
2. Choose a gateway image. The gateway is published only as
   `ghcr.io/block/buzz-webhook-gateway:sha-<full-commit>` (see the "Webhook
   gateway image and chart" workflow runs on `main`), with no `latest` or
   release tag. Pin one, or build your own from `Dockerfile.webhook-gateway`
   at the repository root and use that tag.
3. Generate the secrets once and add them, with the other values, to `.env`:

   ```bash
   openssl rand -hex 24                 # BUZZ_WEBHOOK_DB_PASSWORD
   openssl rand -hex 32                 # BUZZ_WEBHOOK_SIGNING_KEY
   echo "k1:$(openssl rand -base64 32)" # BUZZ_WEBHOOK_SECRET_KEYRING
   ```

   ```bash
   BUZZ_WEBHOOK_GATEWAY_IMAGE=ghcr.io/block/buzz-webhook-gateway:sha-<full-commit>
   BUZZ_WEBHOOK_HOST=hooks.buzz.example.com
   BUZZ_WEBHOOK_DB_PASSWORD=<generated>
   BUZZ_WEBHOOK_SIGNING_KEY=<generated>
   BUZZ_WEBHOOK_SECRET_KEYRING=<generated>
   ```

   `.env.example` has the same block, commented out. `BUZZ_DOMAIN` must also be
   set, because the gateway manages webhooks for that community host.
4. Start with the switch on, and keep it on for every later `run.sh` command
   (`stop`, `upgrade`, `config`, `logs`):

   ```bash
   BUZZ_COMPOSE_TLS=true BUZZ_COMPOSE_WEBHOOKS=true ./run.sh start
   ```

   The relay restarts once to pick up the new setting. Follow the gateway with
   `BUZZ_COMPOSE_WEBHOOKS=true ./run.sh logs webhook-gateway`; the same command
   with `webhook-gateway-migrate` shows the schema step.

The gateway posts messages as each integration's source agent through
`https://<BUZZ_DOMAIN>/events`, so the container needs to reach that public URL.
On a closed relay (`BUZZ_REQUIRE_RELAY_MEMBERSHIP=true`), add the source agent
with `./run.sh add-member <npub-or-hex>`, then add it to the target channel.
Creating integrations and subscriptions is described in the
[gateway README](../../crates/buzz-webhook-gateway/README.md#configure-an-individually-owned-integration).

### Verify

```bash
# The relay advertises the gateway.
curl -fsS -H 'Accept: application/nostr+json' "https://$BUZZ_DOMAIN/" | jq .webhook_gateway_api
# The gateway container reports healthy (its /_readiness probe passes).
BUZZ_COMPOSE_TLS=true BUZZ_COMPOSE_WEBHOOKS=true ./run.sh status
# The gateway answers on its own hostname. A GET gets 405 because intake only accepts POST.
curl -si "https://$BUZZ_WEBHOOK_HOST/v1/webhooks/00000000-0000-0000-0000-000000000000" | head -1
```

The first command should print the gateway origin, such as
`"https://hooks.buzz.example.com"`.

### Turn it off

Stop everything with the switch still on, then start again without it:

```bash
BUZZ_COMPOSE_TLS=true BUZZ_COMPOSE_WEBHOOKS=true ./run.sh stop
BUZZ_COMPOSE_TLS=true ./run.sh start
```

Without the override the relay no longer advertises `webhook_gateway_api`, so
clients hide the Webhooks page. No volumes are deleted. The gateway database stays
in Postgres, so turning the switch back on resumes with the same integrations
as long as the keyring is unchanged. To remove the data, run
`DROP DATABASE buzz_webhook_gateway;` and `DROP ROLE buzz_webhook_gateway;` in
Postgres (use your `BUZZ_WEBHOOK_DB_NAME` and `BUZZ_WEBHOOK_DB_USER` if you
changed them).

## Validation

Before sharing an install link publicly, verify a fresh install with:

```bash
cd deploy/compose
cp .env.example .env
$EDITOR .env
./run.sh config
./run.sh start
curl -fsS "http://127.0.0.1:$(grep -E '^BUZZ_HTTP_PORT=' .env | cut -d= -f2-)/_liveness"
./run.sh status
```
