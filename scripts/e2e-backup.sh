#!/usr/bin/env bash
# Live backup round trip (docs/backups.md) against the local buzz-postgres and
# buzz-minio containers, on throwaway databases and buckets:
#   seed a repository on a relay -> refusals -> backup create -> verify ->
#   damaged backup refused -> restore into an empty database and bucket ->
#   a relay with an empty git cache clones and pushes (#4469).
# Needs debug builds of buzz-relay, buzz-admin and git-credential-nostr, and a
# PostgreSQL client whose major is at least the server's on PATH.
set -euo pipefail
cd "$(dirname "$0")/.."

tag="bk$(openssl rand -hex 4)"
src_db="${tag}_src" dst_db="${tag}_dst" src_bucket="${tag}-src" dst_bucket="${tag}-dst"
work="$(mktemp -d)"
export BUZZ_BACKUP_DIR="$work/backups" BUZZ_E2E_BACKUP_STATE="$work/state"
mkdir -p "$BUZZ_BACKUP_DIR"
# BUZZ_E2E_PG_CONTAINER and BUZZ_E2E_PG_PORT point the run at another server,
# such as a PostgreSQL 16 container.
pg_container="${BUZZ_E2E_PG_CONTAINER:-buzz-postgres}"
pg="postgres://buzz:buzz_dev@localhost:${BUZZ_E2E_PG_PORT:-5432}"
export BUZZ_S3_ENDPOINT=http://localhost:9000 BUZZ_S3_ACCESS_KEY=buzz_dev \
  BUZZ_S3_SECRET_KEY=buzz_dev_secret BUZZ_S3_REGION=us-east-1 BUZZ_S3_ADDRESSING_STYLE=path
psql_admin() { docker exec "$pg_container" psql -U buzz -d postgres -qtAc "$1"; }
sql() { docker exec "$pg_container" psql -U buzz -d "$1" -qtAc "$2"; }
mc() { docker run --rm --network host -e MC_HOST_l="http://buzz_dev:buzz_dev_secret@localhost:9000" pgsty/mc:RELEASE.2026-09-16T00-00-00Z "$@"; }
relay_pid=""
created_dbs=() created_buckets=()
stop_relay() { [[ -n "$relay_pid" ]] && kill "$relay_pid" 2>/dev/null && wait "$relay_pid" 2>/dev/null; relay_pid=""; return 0; }
cleanup() {
  stop_relay
  # Only what this run created.
  for db in "${created_dbs[@]}"; do psql_admin "DROP DATABASE IF EXISTS $db WITH (FORCE)" || true; done
  for b in "${created_buckets[@]}"; do mc rb --force "l/$b" >/dev/null 2>&1 || true; done
  rm -rf "$work"
  return 0
}
trap cleanup EXIT
pass() { printf 'PASS %s\n' "$*"; }
admin() { ./target/debug/buzz-admin "$@"; }
expect_refusal() { # <label> <command...>: must exit 2
  local label="$1"; shift
  set +e; "$@" >"$work/out" 2>&1; local code=$?; set -e
  [[ $code -eq 2 ]] || { cat "$work/out"; echo "FAIL $label: exit $code, wanted 2"; exit 1; }
  pass "$label ($(tail -1 "$work/out"))"
}
start_relay() { # <db> <bucket>
  env DATABASE_URL="$pg/$1" BUZZ_S3_BUCKET="$2" REDIS_URL=redis://localhost:6379 \
    RELAY_URL=ws://localhost:3000 BUZZ_BIND_ADDR=0.0.0.0:3000 \
    BUZZ_RELAY_PRIVATE_KEY="$(openssl rand -hex 32)" BUZZ_REQUIRE_AUTH_TOKEN=false \
    BUZZ_GIT_REPO_PATH="$(mktemp -d "$work/git.XXXX")" BUZZ_BACKUP_DIR="$BUZZ_BACKUP_DIR" \
    ./target/debug/buzz-relay >"$work/relay-$1.log" 2>&1 &
  relay_pid=$!
  for _ in $(seq 1 90); do
    [[ "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:3000/_readiness)" == 200 ]] && return 0
    kill -0 "$relay_pid" 2>/dev/null || { cat "$work/relay-$1.log"; exit 1; }
    sleep 1
  done
  cat "$work/relay-$1.log"; exit 1
}
export BUZZ_E2E_GIT_COMMUNITY_ID=00000000-0000-4000-8000-00000000c0de
e2e() { # <test> <db> <bucket>
  GIT_CREDENTIAL_NOSTR_BIN="$PWD/target/debug/git-credential-nostr" DATABASE_URL="$pg/$2" BUZZ_S3_BUCKET="$3" \
    cargo test -q -p buzz-test-client --test e2e_git "$1" -- --ignored --exact --nocapture
}

for db in "$src_db" "$dst_db"; do psql_admin "CREATE DATABASE $db"; created_dbs+=("$db"); done
for b in "$src_bucket" "$dst_bucket"; do mc mb "l/$b" >/dev/null; created_buckets+=("$b"); done
DATABASE_URL="$pg/$src_db" admin migrate >/dev/null
sql "$src_db" "INSERT INTO communities (id, host) VALUES ('00000000-0000-4000-8000-00000000c0de', 'localhost:3000')"

start_relay "$src_db" "$src_bucket"
e2e git_backup_seed "$src_db" "$src_bucket"
pass "seeded a repository on the source relay"
export DATABASE_URL="$pg/$src_db" BUZZ_S3_BUCKET="$src_bucket"
expect_refusal "create refused while the relay is connected" admin backup create
stop_relay

# Deletion and backup exclude each other through the lock.
docker exec "$pg_container" psql -U buzz -d "$src_db" -qtAc \
  "SELECT pg_advisory_lock(7094711454047892848); SELECT pg_sleep(20)" >/dev/null &
holder=$!; sleep 2
set +e; REDIS_URL="${REDIS_URL:-redis://localhost:6379}" admin deletions drain >"$work/out" 2>&1; set -e
grep -q "a backup or restore is running" "$work/out" || { cat "$work/out"; echo "FAIL deletion during backup"; exit 1; }
pass "deletion refused while a backup holds the lock"
kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null || true
psql_admin "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '$src_db' AND pid <> pg_backend_pid()" >/dev/null

admin backup create >"$work/create.json" 2>"$work/create.log"
id="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["backup"])' "$work/create.json")"
[[ "$id" =~ ^[0-9]{8}T[0-9]{6}Z$ ]] && [[ -f "$BUZZ_BACKUP_DIR/$id/SHA256SUMS" ]]
pass "backup create wrote $id ($(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d["objects"], "objects,", d["sizeBytes"], "bytes")' "$work/create.json"))"
admin backup verify "$id" >/dev/null
pass "backup verify passed"
admin backup restore "$id" --check >/dev/null
pass "restore --check passed"
missing="$(find "$BUZZ_BACKUP_DIR/$id/objects" -type f | head -1)"
mv "$missing" "$work/held-object"
set +e; admin backup restore "$id" --check >/dev/null 2>"$work/check.log"; code=$?; set -e
mv "$work/held-object" "$missing"
[[ $code == 2 ]] || { echo "FAIL restore --check with a missing object: exit $code, wanted 2"; exit 1; }
pass "restore --check refused a missing object ($(tail -1 "$work/check.log"))"

# Damaged copies keep the id under their own root, so each fails for the
# damage itself. The cut-short dump gets fresh checksums, so pg_restore is
# what catches it. A copy whose repository lost a pack at the source (its
# checksums and object count match) restores with a warning, but not once its
# dump is damaged too.
export DATABASE_URL="$pg/$dst_db" BUZZ_S3_BUCKET="$dst_bucket"
damage() { # <name> <damage...>: a copy of the backup under $work/<name>
  mkdir -p "$work/$1" && cp -R "$BUZZ_BACKUP_DIR/$id" "$work/$1/$id"
  python3 - "$work/$1/$id" "${@:2}" <<'PY'
import hashlib, json, os, sys
d, damages = sys.argv[1], sys.argv[2:]
dump = f"{d}/database.dump"
for damage in damages:
    if damage == "flip":
        with open(dump, "r+b") as f: f.seek(os.path.getsize(dump) // 2); b = f.read(1); f.seek(-1, 1); f.write(bytes([b[0] ^ 0xFF]))
    elif damage == "truncate":
        os.truncate(dump, os.path.getsize(dump) // 2)
    elif damage == "pack":
        repo = json.load(open(f"{d}/git-repositories.json"))[0]
        head = json.load(open(f"{d}/objects/manifests/{repo['manifest']}"))
        os.remove(f"{d}/objects/{head['packs'][0]}")
        m = json.load(open(f"{d}/manifest.json")); m["objectCount"] -= 1
        json.dump(m, open(f"{d}/manifest.json", "w"))
if damages != ["flip"]:
    lines = []
    for root, _, files in os.walk(d):
        for name in files:
            rel = os.path.relpath(os.path.join(root, name), d)
            if rel != "SHA256SUMS":
                lines.append(f"{hashlib.sha256(open(os.path.join(root, name), 'rb').read()).hexdigest()}  {rel}\n")
    open(f"{d}/SHA256SUMS", "w").write("".join(sorted(lines, key=lambda l: l.split("  ", 1)[1])))
PY
}
for case in flip truncate "pack truncate"; do
  name="${case// /-}"; damage "$name" $case
  expect_refusal "restore of a $case-damaged backup" env BUZZ_BACKUP_DIR="$work/$name" ./target/debug/buzz-admin backup restore "$id"
done
damage pack pack
env BUZZ_BACKUP_DIR="$work/pack" ./target/debug/buzz-admin backup restore "$id" --check >/dev/null 2>"$work/check.log"
grep -q "^warning: git repository .*pack" "$work/check.log" || { cat "$work/check.log"; echo "FAIL broken repository: no warning"; exit 1; }
pass "restore --check passes a backup with an already-broken repository, warning: $(grep -m1 ^warning "$work/check.log")"
[[ "$(sql "$dst_db" "SELECT count(*) FROM pg_tables WHERE schemaname = 'public'")" == 0 ]]
[[ -z "$(mc ls "l/$dst_bucket")" ]]
pass "the empty database and bucket are unchanged"

admin backup restore "$id" >/dev/null
pass "restore into an empty database and bucket"
for t in events git_repo_names channels; do
  a="$(sql "$src_db" "SELECT count(*) FROM $t")"; b="$(sql "$dst_db" "SELECT count(*) FROM $t")"
  [[ "$a" == "$b" ]] || { echo "FAIL $t: $a vs $b"; exit 1; }
done
[[ "$(mc ls -r "l/$src_bucket" | grep -v -e ' probe/' -e ' pointers/' | awk '{print $NF}' | sort)" == \
   "$(mc ls -r "l/$dst_bucket" | awk '{print $NF}' | sort)" ]]
pass "restored rows and object keys match the source"
expect_refusal "a second restore into a non-empty database" admin backup restore "$id"

start_relay "$dst_db" "$dst_bucket"
e2e git_backup_check "$dst_db" "$dst_bucket"
pass "restored relay with an empty git cache clones the seeded commit and accepts a push (#4469)"
echo "ALL PASS"
