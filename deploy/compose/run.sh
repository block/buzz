#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "${SCRIPT_DIR}"

COMPOSE_FILES=(-f compose.yml)
if [[ "${BUZZ_COMPOSE_TLS:-false}" == "true" ]]; then
  COMPOSE_FILES+=(-f compose.caddy.yml)
fi
if [[ "${BUZZ_COMPOSE_DEV:-false}" == "true" ]]; then
  COMPOSE_FILES+=(-f compose.dev.yml)
fi
# One-off backup containers mount ./backups themselves, so they leave out the
# relay's read-only mount.
ONE_OFF_FILES=("${COMPOSE_FILES[@]}")
if [[ "${BUZZ_COMPOSE_BACKUPS:-false}" == "true" ]]; then
  COMPOSE_FILES+=(-f compose.backups.yml)
fi

compose() {
  BUZZ_BACKUP_GID="${BUZZ_BACKUP_GID:-$(id -g)}" \
    docker compose --env-file .env "${COMPOSE_FILES[@]}" "$@"
}

# Backups are unencrypted and hold private messages and webhook secrets, so
# buzz-admin makes each one 0700. With BUZZ_COMPOSE_BACKUPS=true the relay
# reads them through the host user's group, so open ./backups and every
# finished backup to that group, including ones made before the option was
# on. Never to other users, and never a run's .partial folder. Does nothing
# with the option off; fails (status 1) if a folder can't be opened.
open_backups() {
  [[ "${BUZZ_COMPOSE_BACKUPS:-false}" == "true" ]] || return 0
  mkdir -p backups && chmod 0750 backups || return 1
  local dir status=0
  for dir in backups/*; do
    if [[ "${dir#backups/}" =~ ^[0-9]{8}T[0-9]{6}Z$ && -d "${dir}" && ! -L "${dir}" ]]; then
      chmod 0750 "${dir}" || status=1
    fi
  done
  return "${status}"
}

# Before a relay start: a folder it can't open must not keep it down.
open_backups_or_warn() {
  open_backups || echo "warning: couldn't open ./backups to the relay; it may not list them" >&2
}

# Runs buzz-admin in a one-off relay container with the relay stopped. It runs
# as the host user so the backups it writes belong to the operator, and stay
# readable by the relay image's user.
backup_admin() {
  local mount="$1"
  shift
  docker compose --env-file .env "${ONE_OFF_FILES[@]}" run --rm --no-deps \
    --user "$(id -u):$(id -g)" \
    --volume "${SCRIPT_DIR}/backups:/backups${mount}" \
    --env BUZZ_BACKUP_DIR=/backups \
    --entrypoint /usr/local/bin/buzz-admin relay backup "$@"
}

backup_create() {
  # ./backups is closed (or opened to the relay's group) before the relay
  # stops, refusing here if it can't be. An older backup folder that can't
  # be opened only warns.
  mkdir -p backups
  if [[ "${BUZZ_COMPOSE_BACKUPS:-false}" == "true" ]]; then
    chmod 0750 backups
    open_backups_or_warn
  else
    chmod 0700 backups
  fi
  compose up -d --wait postgres minio
  compose stop relay
  # Start the relay again whether or not the backup succeeded, able to read
  # the new backup.
  trap 'open_backups_or_warn; compose up -d --wait relay' EXIT
  backup_admin "" create
}

# The named volumes of this Compose project that hold relay state, so a test
# project never touches another install's data.
state_volumes() {
  local project volume
  project="$(compose config | sed -n 's/^name: //p' | head -n 1)"
  for volume in buzz-postgres-data buzz-minio-data buzz-redis-data; do
    docker volume ls --quiet \
      --filter "label=com.docker.compose.project=${project}" \
      --filter "label=com.docker.compose.volume=${volume}"
  done
}

# What would otherwise fail only after the volumes are deleted: an image that
# isn't here and can't be pulled, or a Postgres older than the dump's pg_dump.
restore_preflight() {
  local id="$1" images image dump_major server_major
  images="$(compose config --images)"
  for image in ${images}; do
    if ! docker image inspect "${image}" >/dev/null 2>&1 && ! docker pull --quiet "${image}" >/dev/null; then
      echo "Image ${image} isn't available; nothing changed." >&2
      exit 1
    fi
  done
  dump_major="$(sed -n 's/.*"pgDumpVersion": *"[^"]*PostgreSQL) \([0-9]*\).*/\1/p' "backups/${id}/manifest.json")"
  # A plain container: `compose run` would create the project's data volume.
  server_major="$(docker run --rm --entrypoint postgres "$(compose config --images postgres)" --version | sed -n 's/.*PostgreSQL) \([0-9]*\).*/\1/p')"
  if [[ -z "${dump_major}" || -z "${server_major}" ]]; then
    echo "Can't compare the backup's pg_dump version with the configured Postgres; nothing changed." >&2
    exit 1
  fi
  if (( dump_major > server_major )); then
    echo "Backup ${id} was dumped by pg_dump ${dump_major}; the configured Postgres is ${server_major}. Use PostgreSQL ${dump_major} or newer; nothing changed." >&2
    exit 1
  fi
}

backup_restore() {
  local id="" yes=false arg
  for arg in "$@"; do
    case "${arg}" in
      --yes) yes=true ;;
      *) id="${arg}" ;;
    esac
  done
  if [[ ! "${id}" =~ ^[0-9]{8}T[0-9]{6}Z$ ]]; then
    echo "Usage: ./run.sh restore <backup-id> [--yes]; ids look like 20261229T140000Z" >&2
    exit 1
  fi
  if [[ ! -d "backups/${id}" ]]; then
    echo "No backup at deploy/compose/backups/${id}" >&2
    exit 1
  fi
  # The relay starts right after restore, before the search index is rebuilt,
  # so it must not serve search from OpenSearch.
  local search
  # The new name wins whenever it is set; the old one counts only without it.
  search="$(compose config | awk '/^  relay:$/ { relay = 1; next } /^  [a-z]/ { relay = 0 }
    relay && /^ +BUZZ_SEARCH_BACKEND:/ { sub(/^[^:]*:/, ""); new = $0; has_new = 1 }
    relay && /^ +BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_BACKEND:/ { sub(/^[^:]*:/, ""); old = $0 }
    END { v = has_new ? new : old; gsub(/["\047]/, "", v); gsub(/^[ \t]+|[ \t]+$/, "", v); print v }')"
  if grep -qixE '2|opensearch' <<<"${search}"; then
    echo "The relay serves search from OpenSearch. Set BUZZ_SEARCH_BACKEND=postgres (and any live flag that overrides it) before restoring." >&2
    exit 1
  fi
  # Check first, while everything still runs: a damaged backup, or one from
  # another schema version, is refused before anything is deleted. Plain
  # containers: `compose run` would create the project's volumes.
  local relay_image
  relay_image="$(compose config | awk '/^  relay:$/ { relay = 1; next } /^  [a-z]/ { relay = 0 } relay && /^    image:/ { print $2 }')"
  docker run --rm --user "$(id -u):$(id -g)" \
    --volume "${SCRIPT_DIR}/backups:/backups:ro" \
    --env BUZZ_BACKUP_DIR=/backups \
    --entrypoint /usr/local/bin/buzz-admin "${relay_image}" \
    backup restore "${id}" --check
  restore_preflight "${id}"

  local volumes
  volumes="$(state_volumes)"
  if [[ -n "${volumes}" ]]; then
    # Redis goes too: its caches and rate limits describe the data being
    # replaced, and a rolled-back relay must not trust them.
    cat <<MSG
Restoring ${id} deletes this install's database, object storage and Redis
data, in these Docker volumes:
${volumes}
MSG
    if [[ "${yes}" != true ]]; then
      if [[ ! -t 0 ]]; then
        echo "Refusing to delete data without a terminal; pass --yes to confirm." >&2
        exit 1
      fi
      read -r -p "Type yes to delete them and restore: " answer
      if [[ "${answer}" != yes ]]; then
        echo "Nothing changed." >&2
        exit 1
      fi
    fi
  fi

  compose stop relay
  if [[ -n "${volumes}" ]]; then
    compose rm --stop --force postgres minio redis
    # shellcheck disable=SC2086 # one volume name per line
    docker volume rm ${volumes} >/dev/null
  fi
  compose up -d --wait postgres minio redis
  compose run --rm --no-deps minio-init
  backup_admin ":ro" restore "${id}"
  # Reached only when every step above succeeded (set -e). A failed run leaves
  # the relay stopped; running restore again recreates the volumes.
  open_backups_or_warn
  compose up -d --wait relay
}

require_env() {
  if [[ ! -f .env ]]; then
    cat >&2 <<'MSG'
Missing deploy/compose/.env.

Copy .env.example to .env and replace every CHANGE_ME value, or run the bootstrap
script once it lands. Do not start production with generated secrets missing.
MSG
    exit 1
  fi
  if grep -Eq '^[[:space:]]*[A-Za-z_][A-Za-z0-9_]*=.*CHANGE_ME' .env; then
    cat >&2 <<'MSG'
deploy/compose/.env still contains CHANGE_ME placeholders.
Generate stable secrets first; these values must not rotate on restart.
MSG
    exit 1
  fi
}

backup_hint() {
  cat <<'MSG'
Back up these before upgrades and on a regular schedule:

- deploy/compose/.env, especially BUZZ_RELAY_PRIVATE_KEY, DB/Redis/S3 secrets, and BUZZ_GIT_HOOK_HMAC_SECRET
- The owner private key if bootstrap generated one for RELAY_OWNER_PUBKEY
- Postgres data and MinIO/S3 bucket contents: ./run.sh backup writes both to deploy/compose/backups/<id>
- Caddy data/config volumes if using compose.caddy.yml

Keep Postgres + object/git state snapshots from the same maintenance window.
MSG
}

case "${1:-help}" in
  start|up)
    require_env
    open_backups_or_warn
    compose up -d --wait
    ;;
  stop|down)
    compose down
    ;;
  restart)
    require_env
    open_backups_or_warn
    compose up -d --wait --force-recreate relay
    ;;
  pull)
    require_env
    compose pull
    ;;
  upgrade)
    require_env
    compose pull
    open_backups_or_warn
    compose up -d --wait
    backup_hint
    ;;
  logs)
    shift || true
    compose logs -f "${@:-relay}"
    ;;
  status|ps)
    compose ps
    ;;
  config)
    require_env
    compose config
    ;;
  backup-hint)
    backup_hint
    ;;
  backup)
    require_env
    backup_create
    ;;
  restore)
    require_env
    backup_restore "${@:2}"
    ;;
  add-member)
    docker compose exec relay /usr/local/bin/buzz-admin add-member --pubkey "${2:?Usage: ./run.sh add-member <npub-or-hex> [--role member|admin]}" "${@:3}"
    ;;
  remove-member)
    docker compose exec relay /usr/local/bin/buzz-admin remove-member --pubkey "${2:?Usage: ./run.sh remove-member <npub-or-hex> [--role member|admin]}" "${@:3}"
    ;;
  list-members)
    docker compose exec relay /usr/local/bin/buzz-admin list-members
    ;;
  help|-h|--help)
    cat <<'MSG'
Usage: ./run.sh <command>

Commands:
  start         Start Buzz with docker compose up -d --wait
  stop          Stop containers without deleting volumes
  restart       Recreate the relay after env/image changes
  pull          Pull configured images
  upgrade       After changing the BUZZ_IMAGE tag in .env, pull and restart
  logs [svc]    Follow logs (default: relay)
  status        Show compose service status
  config        Render merged compose config
  backup-hint   Print the production backup checklist
  backup        Stop the relay, write a backup to ./backups/<id>, start it again
  restore <id> [--yes]
                Verify ./backups/<id>, then (after confirming) stop the relay,
                recreate the database, object storage and Redis volumes,
                restore into them and start the relay

  add-member <npub-or-hex> [--role member|admin]
                Add a relay member (default role: member)
  remove-member <npub-or-hex> [--role member|admin]
                Remove a relay member
  list-members  List all relay members

  Note: when adding multiple members in a loop, add `sleep 1` between
  invocations to avoid same-second timestamp collisions in the kind:13534
  roster event. Do not use parallel adds (e.g. xargs -P).

Environment switches:
  BUZZ_COMPOSE_TLS=true   Include compose.caddy.yml for automatic HTTPS
  BUZZ_COMPOSE_DEV=true   Include compose.dev.yml for local admin ports/tools
  BUZZ_COMPOSE_BACKUPS=true
                          Include compose.backups.yml so the relay can list
                          and verify ./backups (read-only)
MSG
    ;;
  *)
    echo "Unknown command: $1" >&2
    echo "Run ./run.sh help" >&2
    exit 1
    ;;
esac
