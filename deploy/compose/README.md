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

### Backups

Backups need a relay image newer than 0.5.0, whose `buzz-admin` has no `backup` command: set `BUZZ_IMAGE` in `.env` to a build with backups.

`./run.sh backup` stops the relay, writes the database and bucket to
`deploy/compose/backups/<id>` from a one-off container, then starts the relay
again, even when the backup fails. The backup does not include the secrets in
`.env`; keep those separately.

`./run.sh restore <id>` first checks `backups/<id>` while everything still
runs; a damaged backup, or one from another schema version, stops it with
nothing changed. It then lists the
Postgres, object storage and Redis volumes of this Compose project it will
delete and asks you to type `yes` (`--yes` skips the question; without a
terminal it refuses unless given). It stops the relay, recreates those volumes,
restores the backup and starts the relay only when every step succeeded. Redis
is cleared because its caches describe the replaced data. If a step fails, the
relay stays stopped; run the same command again.

A git repository that was already broken when the backup was taken (a missing
or damaged pack or manifest) doesn't block a restore: the check prints a
warning for each one before the confirmation, and with `--yes` prints them and
continues. Those repositories come back as broken as they were. Damage to the
backup itself still refuses.

Search must be on Postgres before a restore starts: set
`BUZZ_SEARCH_BACKEND=postgres` in `.env`, and the same in any live flag
provider that overrides it. Restore refuses while the relay's environment
selects OpenSearch, because the restored relay starts before its search index
is rebuilt.

If the relay uses a read replica, remove `READ_DATABASE_URL` from `.env` before you restore, because a replica of the old database can serve messages that aren't in the backup. Set it again only when it points to a replica of the restored database that has caught up.

Set `BUZZ_COMPOSE_BACKUPS=true` to let the relay list and verify these backups
from the app. The relay mounts `backups/` read-only; only `./run.sh backup`
writes there. Backups are written as your host user, so run both commands as
the same user.

A backup is unencrypted and holds private messages and workflow webhook
secrets, so each one is readable only by the user who made it. With
`BUZZ_COMPOSE_BACKUPS=true`, `run.sh` opens `backups/` and each finished backup
to your user's primary group, which the relay joins, and it does this for older
backups too. If your host gives several users one primary group, such as
`users`, they can read the backups as well. Other users never can.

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
