#!/usr/bin/env bash
# OUT-OF-BAND MAINTENANCE: deletes the old copies of the lists the relay signs
# (kinds 13534, 13535, 39000, 39001 and 39002) that relays before
# block/buzz#9586 soft-deleted. plan_superseded_relay_list_deletes.sql defines
# which rows go; read its header first. Relays keep serving while it runs.
#
# Run it only after every serving relay runs #9586 or later. An older relay
# still soft-deletes these lists, and its new soft-deleted rows stay until the
# next run.
#
# It reads the candidate rows once, then deletes them in batches. Each batch
# is one READ COMMITTED transaction in one community. It takes the shared
# community deletion lock, then deletes its rows, and their event_mentions
# rows, only while the community is active and not deleted. It deletes a row
# only if it is still a soft-deleted relay-signed row of one of these kinds
# that no moderation report targets. A row with a newer row in its list keeps
# one, so the batch does not check that again. A batch that finds its
# community not active stops that community; its rows go with its deletion.
# A batch that fails in the database (for example, it waits longer than
# LOCK_TIMEOUT for the lock while that community is being deleted) is rolled
# back, and the script reports it, skips the rest of that community, and goes
# on with the others. If psql cannot reach the database, it stops.
#
# At the end it reads the plan again and fails if a candidate row remains
# (for example, one an old relay soft-deleted during the run); run it again.
# It is safe to stop and rerun at any point.
#
# Usage:
#   DATABASE_URL=postgres://... \
#     scripts/maintenance/delete_superseded_relay_lists.sh [--dry-run] \
#     [--batch-size N] <relay pubkey, 64 hex> [community host]
#
# The relay pubkey is the public key of BUZZ_RELAY_PRIVATE_KEY. Without a
# community host, it covers every active community. --dry-run prints the plan
# summary and deletes nothing. --batch-size is 1 to 1000 (default 25). It
# counts events, and each event takes its event_mentions rows with it: a
# 39002 roster or a 13535 archived list mentions every member it lists, so
# one row can carry hundreds of mention rows. Keep batches small on a large
# community, and watch replica lag.
# LOCK_TIMEOUT (default 5s) and STATEMENT_TIMEOUT (default 60s) apply to each
# batch. The script needs psql.
set -euo pipefail

usage() {
    echo "usage: $0 [--dry-run] [--batch-size N] <relay pubkey hex> [community host]" >&2
    exit 2
}

dry_run=false
batch_size=25
while [[ $# -gt 0 ]]; do
    case $1 in
    --dry-run) dry_run=true; shift ;;
    --batch-size) [[ $# -ge 2 ]] || usage; batch_size=$2; shift 2 ;;
    --*) usage ;;
    *) break ;;
    esac
done
[[ $# -eq 1 || $# -eq 2 ]] || usage
relay_pubkey=$1
host=${2:-}
[[ $relay_pubkey =~ ^[0-9a-fA-F]{64}$ ]] || {
    echo "relay pubkey must be 64 hex characters" >&2
    exit 2
}
[[ $batch_size =~ ^[0-9]+$ ]] && ((batch_size >= 1 && batch_size <= 1000)) || {
    echo "--batch-size must be 1 to 1000" >&2
    exit 2
}
: "${DATABASE_URL:?set DATABASE_URL}"
lock_timeout=${LOCK_TIMEOUT:-5s}
statement_timeout=${STATEMENT_TIMEOUT:-60s}
plan_sql="$(cd "$(dirname "$0")" && pwd)/plan_superseded_relay_list_deletes.sql"
# created_at goes out and back in as text, so fix its format.
export PGTZ=UTC PGDATESTYLE=ISO

psql_base=(psql "$DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -v relay_pubkey="$relay_pubkey")
if [[ -n $host ]]; then
    psql_base+=(-v community_host="$host")
fi

if $dry_run; then
    "${psql_base[@]}" -f "$plan_sql"
    exit 0
fi

plan=$(mktemp)
trap 'rm -f "$plan"' EXIT
"${psql_base[@]}" -v list=1 -A -t -F '|' -f "$plan_sql" >"$plan"

deleted=0
mentions=0
skipped_communities=0
failed_communities=0

# Deletes the rows in the batch arrays. Prints "<active> <events> <mentions>".
run_batch() {
    psql "$DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -A -t -F ' ' \
        -v relay_pubkey="$relay_pubkey" -v community_id="$batch_community" \
        -v created_ats="{$(IFS=,; echo "${batch_created[*]}")}" \
        -v ids="{$(IFS=,; echo "${batch_ids[*]}")}" \
        -v lock_timeout="$lock_timeout" -v statement_timeout="$statement_timeout" <<'SQL'
BEGIN ISOLATION LEVEL READ COMMITTED;
SET LOCAL lock_timeout = :'lock_timeout';
SET LOCAL statement_timeout = :'statement_timeout';
SELECT pg_advisory_xact_lock_shared(
    hashtextextended('buzz-community-deletion:' || :'community_id'::uuid::text, 0)
) \gset
-- The ANY arrays let the planner prune partitions and seek the primary key;
-- the IN list keeps the delete to the listed (created_at, id) pairs.
WITH active AS (
    SELECT 1 FROM communities
    WHERE id = :'community_id' AND deletion_state = 'active' AND deleted_at IS NULL
),
batch AS (
    SELECT k.created_at, decode(k.id, 'hex') AS id
    FROM unnest(:'created_ats'::timestamptz[], :'ids'::text[]) AS k(created_at, id)
),
gone AS (
    DELETE FROM events e
    WHERE EXISTS (SELECT 1 FROM active)
      AND e.community_id = :'community_id'
      AND e.created_at = ANY (:'created_ats'::timestamptz[])
      AND e.id = ANY (ARRAY(SELECT id FROM batch))
      AND (e.created_at, e.id) IN (SELECT created_at, id FROM batch)
      AND e.kind IN (13534, 13535, 39000, 39001, 39002)
      AND e.pubkey = decode(:'relay_pubkey', 'hex')
      AND e.deleted_at IS NOT NULL
      AND NOT EXISTS (
          SELECT 1 FROM moderation_reports mr
          WHERE mr.community_id = e.community_id AND mr.target_event_id = e.id
      )
    RETURNING e.id
),
gone_mentions AS (
    DELETE FROM event_mentions m
    USING gone
    WHERE m.community_id = :'community_id' AND m.event_id = gone.id
    RETURNING 1
)
SELECT EXISTS (SELECT 1 FROM active),
       (SELECT count(*) FROM gone),
       (SELECT count(*) FROM gone_mentions);
COMMIT;
SQL
}

batch_community=
batch_created=()
batch_ids=()
stopped_community=

flush_batch() {
    [[ ${#batch_ids[@]} -gt 0 ]] || return 0
    local result active events gone_mentions status=0
    result=$(run_batch) || status=$?
    if [[ $status -eq 3 ]]; then
        # ON_ERROR_STOP: an SQL error, so the batch rolled back.
        echo "a batch in community $batch_community failed (see the psql error" \
            "above); skipping its rows" >&2
        stopped_community=$batch_community
        failed_communities=$((failed_communities + 1))
    elif [[ $status -ne 0 ]]; then
        echo "psql failed (exit $status) in community $batch_community; stopping" >&2
        exit 1
    fi
    batch_created=()
    batch_ids=()
    [[ $status -eq 0 ]] || return 0
    read -r active events gone_mentions <<<"$result"
    if [[ $active != t ]]; then
        echo "community $batch_community is no longer active; skipping its rows" >&2
        stopped_community=$batch_community
        skipped_communities=$((skipped_communities + 1))
    else
        deleted=$((deleted + events))
        mentions=$((mentions + gone_mentions))
    fi
}

while IFS='|' read -r community created_at id; do
    [[ $community == "$stopped_community" ]] && continue
    if [[ $community != "$batch_community" || ${#batch_ids[@]} -ge $batch_size ]]; then
        flush_batch
        [[ $community == "$stopped_community" ]] && continue
        batch_community=$community
    fi
    batch_created+=("\"$created_at\"")
    batch_ids+=("$id")
done <"$plan"
flush_batch

listed=$(wc -l <"$plan")
"${psql_base[@]}" -v list=1 -A -t -F '|' -f "$plan_sql" >"$plan"
remaining=$(($(wc -l <"$plan")))
echo "listed $((listed)) candidates; deleted $deleted events and $mentions event_mentions rows;" \
    "skipped $skipped_communities communities that stopped being active" \
    "and $failed_communities with a failed batch;" \
    "remaining candidates $remaining"
if [[ $remaining -ne 0 ]]; then
    echo "candidate rows remain; run the script again" >&2
    exit 1
fi
