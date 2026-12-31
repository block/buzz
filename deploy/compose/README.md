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

## Device pairing

Mobile QR pairing (NIP-AB) needs the `buzz-pair-relay` sidecar: a
membership-gated (NIP-43) relay rejects unpaired devices, so the pairing
handshake runs through a separate ephemeral relay instead. Without it, phones
scanning the desktop QR fail with a WebSocket 404 on `<relay>/pair`.

The TLS stack includes the sidecar by default (`compose.pair.yml`):

- Runs `buzz-pair-relay` from the same relay image.
- Caddy routes `/pair` to it; everything else still goes to the relay.
- Sets `BUZZ_PAIRING_RELAY_URL=wss://$BUZZ_DOMAIN/pair` on the relay so the
  pairing URL is advertised in NIP-11.

Set `BUZZ_COMPOSE_PAIRING=false` to opt out — `/pair` then returns 502 from
Caddy. Pairing is not wired for the non-TLS stack: there is no reverse proxy
to route `/pair`, and iOS requires `wss://` anyway.

Verify after `./run.sh start`:

```bash
curl -fsS "https://<your-domain>" -H 'Accept: application/nostr+json' | grep -o 'pairing_relay_url[^,]*'
curl -is "https://<your-domain>/pair" | head -1   # expect HTTP 400 (non-WebSocket request rejected)
```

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
