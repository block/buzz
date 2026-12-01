#!/usr/bin/env bash
# Destructive, synthetic journey against a disposable loopback relay/database.
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
: "${BUZZ_SYNTHETIC_DISCOVERY_TEST:?set to 1 only for a disposable local relay}"
[[ "$BUZZ_SYNTHETIC_DISCOVERY_TEST" == 1 ]]
: "${DATABASE_URL:?set to the disposable relay database}"
: "${BUZZ_RELAY_URL:?set to the running loopback relay HTTP URL}"
: "${RELAY_URL:?set to that relay's advertised URL}"
: "${BUZZ_RELAY_PRIVATE_KEY:?set to that relay's signing key}"
# Refuse even an accidentally inherited production target. No credentials print.
python3 - <<'PY'
import os
from urllib.parse import urlparse
for name in ('DATABASE_URL', 'BUZZ_RELAY_URL', 'RELAY_URL'):
    if urlparse(os.environ[name]).hostname not in ('localhost', '127.0.0.1', '::1'):
        raise SystemExit(f'{name} must address a disposable loopback service')
PY
BIN_DIR="${BUZZ_TEST_BIN_DIR:-$REPO_ROOT/target/release}"
BUZZ="$BIN_DIR/buzz"
ADMIN="$BIN_DIR/buzz-admin"
unset BUZZ_AUTH_TAG READ_DATABASE_URL
export BUZZ_RELAY_URL RELAY_URL BUZZ_RELAY_PRIVATE_KEY
key_field() { awk -v label="$1" '$1 == label && $2 == "key:" { print $3 }'; }
A="$("$ADMIN" generate-key)"
B="$("$ADMIN" generate-key)"
A_SK="$(key_field Secret <<<"$A")"
A_PK="$(key_field Public <<<"$A")"
B_SK="$(key_field Secret <<<"$B")"
B_PK="$(key_field Public <<<"$B")"
export BUZZ_PRIVATE_KEY="$A_SK"
CHANNEL="$("$BUZZ" dms open --pubkey "$B_PK" | jq -er '.dm_id')"
# Bind every SQL statement to the exact community host AND synthetic DM UUID.
# Community lookup uses the same authority normalization as these loopback URLs.
HOST="$(python3 - <<'PY'
import os
from urllib.parse import urlparse
print(urlparse(os.environ['RELAY_URL']).netloc)
PY
)"
sql() { psql "$DATABASE_URL" -AtX -v ON_ERROR_STOP=1 --set=channel="$CHANNEL" --set=host="$HOST"; }
heads() {
  sql <<'SQL'
SELECT COALESCE(jsonb_agg(jsonb_build_array(kind,encode(id,'hex'),tags) ORDER BY kind,id),'[]')
FROM events WHERE community_id=(SELECT id FROM communities WHERE host=:'host')
AND channel_id=:'channel'::uuid AND kind IN (39000,39001,39002) AND deleted_at IS NULL;
SQL
}
ORIGINAL="$(heads)"
jq -e 'length == 3' <<<"$ORIGINAL" >/dev/null
sql <<'SQL' >/dev/null
UPDATE channels SET created_at=now()-interval '30 days'
WHERE community_id=(SELECT id FROM communities WHERE host=:'host') AND id=:'channel'::uuid;
DELETE FROM events WHERE community_id=(SELECT id FROM communities WHERE host=:'host')
AND channel_id=:'channel'::uuid AND kind IN (39001,39002);
SQL
set +e
CHECK="$("$ADMIN" reconcile-channels --channel "$CHANNEL" --check)"
STATUS=$?
set -e
[[ "$STATUS" == 6 ]]
jq -e '.channels[0].missing_before == [39001,39002] and .channels[0].written == []' <<<"$CHECK" >/dev/null
REPAIR="$("$ADMIN" reconcile-channels --channel "$CHANNEL" --repair-missing)"
jq -e '.channels[0].written == [39001,39002] and .channels[0].missing_after == []' <<<"$REPAIR" >/dev/null
HEALTHY="$(heads)"
# The still-healthy metadata coordinate must be byte-for-byte unchanged.
[[ "$(jq -c 'map(select(.[0] == 39000))' <<<"$ORIGINAL")" == "$(jq -c 'map(select(.[0] == 39000))' <<<"$HEALTHY")" ]]
for SK in "$A_SK" "$B_SK"; do
  export BUZZ_PRIVATE_KEY="$SK"
  "$BUZZ" dms list | jq -e --arg id "$CHANNEL" 'any(.[]; .dm_id == $id)' >/dev/null
  "$BUZZ" channels members --channel "$CHANNEL" | jq -e --arg a "$A_PK" --arg b "$B_PK" \
    'length == 2 and any(.[]; .pubkey == $a) and any(.[]; .pubkey == $b)' >/dev/null
done
export BUZZ_PRIVATE_KEY="$A_SK"
FIRST="$("$BUZZ" messages send --channel "$CHANNEL" --content 'synthetic discovery repair: first participant' | jq -er 'select(.accepted).event_id')"
export BUZZ_PRIVATE_KEY="$B_SK"
"$BUZZ" messages get --channel "$CHANNEL" | jq -e --arg id "$FIRST" 'any(.[]; .id == $id)' >/dev/null
SECOND="$("$BUZZ" messages send --channel "$CHANNEL" --content 'synthetic discovery repair: second participant' | jq -er 'select(.accepted).event_id')"
export BUZZ_PRIVATE_KEY="$A_SK"
"$BUZZ" messages get --channel "$CHANNEL" | jq -e --arg id "$SECOND" 'any(.[]; .id == $id)' >/dev/null
# Both healthy reopen paths and a second repair must leave all signed heads alone.
"$BUZZ" dms open --pubkey "$B_PK" | jq -e --arg id "$CHANNEL" '.dm_id == $id' >/dev/null
export BUZZ_PRIVATE_KEY="$B_SK"
"$BUZZ" dms open --pubkey "$A_PK" | jq -e --arg id "$CHANNEL" '.dm_id == $id' >/dev/null
"$ADMIN" reconcile-channels --channel "$CHANNEL" --repair-missing | jq -e '.channels[0].written == []' >/dev/null
[[ "$(heads)" == "$HEALTHY" ]]
printf 'PASS historical partial repair; participant discovery; bidirectional messages; healthy reopen/repair no writes (channel=%s)\n' "$CHANNEL"
