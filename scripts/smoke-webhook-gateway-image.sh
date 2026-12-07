#!/usr/bin/env bash
# Exercise the migration and runtime entrypoints on an isolated Docker network.
set -euo pipefail

image=${1:?usage: smoke-webhook-gateway-image.sh IMAGE}
network=$(docker network create "webhook-smoke-$$")
database=
gateway=
cleanup() {
  if [[ -n "$gateway" ]]; then docker rm -f "$gateway" >/dev/null; fi
  if [[ -n "$database" ]]; then docker rm -fv "$database" >/dev/null; fi
  docker network rm "$network" >/dev/null
}
trap cleanup EXIT

database=$(docker run -d --network "$network" --network-alias db \
  -e POSTGRES_PASSWORD=smoke -e POSTGRES_DB=gateway postgres:17-alpine)
for ((i=0; i<60; i++)); do
  if docker exec "$database" pg_isready -h 127.0.0.1 -U postgres -d gateway >/dev/null; then break; fi
  sleep 1
done
docker exec "$database" psql -v ON_ERROR_STOP=1 -U postgres -d gateway \
  -c "CREATE ROLE gateway_runtime LOGIN PASSWORD 'smoke'"

docker run --rm --read-only --network "$network" \
  -e DATABASE_URL=postgres://postgres:smoke@db/gateway \
  -e BUZZ_WEBHOOK_RUNTIME_DATABASE_ROLE=gateway_runtime "$image" --migrate-only

# Generate disposable signing material for this run.
BUZZ_WEBHOOK_SIGNING_KEY=$(openssl rand -hex 32)
BUZZ_WEBHOOK_SECRET_KEYRING="smoke:$(openssl rand -base64 32)"
export BUZZ_WEBHOOK_SIGNING_KEY BUZZ_WEBHOOK_SECRET_KEYRING
gateway=$(docker run -d --read-only --network "$network" -p 127.0.0.1::8080 -p 127.0.0.1::8081 \
  -e DATABASE_URL=postgres://gateway_runtime:smoke@db/gateway \
  -e BUZZ_WEBHOOK_SIGNING_KEY -e BUZZ_WEBHOOK_SECRET_KEYRING "$image")
address=$(docker port "$gateway" 8080/tcp)
private=$(docker port "$gateway" 8081/tcp)
curl --fail --silent --show-error --retry 15 --retry-all-errors --retry-delay 1 --max-time 3 \
  "http://$private/_readiness" || { docker logs "$gateway"; exit 1; }
curl --fail --silent --show-error --max-time 3 "http://$private/_liveness"
curl --fail --silent --show-error --max-time 3 --output /dev/null "http://$address/metrics"
for path in /_liveness /_readiness /v1/integrations /v1/operations/00000000-0000-0000-0000-000000000001; do
  status=$(curl --silent --show-error --max-time 3 --output /dev/null --write-out '%{http_code}' "http://$address$path")
  if [[ "$status" != 404 ]]; then
    echo "Expected 404 for $path, got $status" >&2
    exit 1
  fi
done
