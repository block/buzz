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
# LOCK_TIMEOUT for the lock, or runs longer than STATEMENT_TIMEOUT) is rolled
# back, and the script reports it, skips the rest of that community, and goes
# on with the others. If psql cannot reach the database, it stops.
#
# At the end it reads the plan again and fails if a candidate row remains
# (for example, one an old relay soft-deleted during the run); run it again.
# It is safe to stop and rerun at any point.
#
# Usage:
#   DATABASE_URL=postgres://... \
#     scripts/maintenance/delete_superseded_relay_lists.sh \
#     [--dry-run | --rehearse] [--batch-size N] [--max-mentions N] \
#     [--max-batches N] [--pause SECONDS] \
#     <relay pubkey, 64 hex> [community host]
#
# The relay pubkey is the public key of BUZZ_RELAY_PRIVATE_KEY. Without a
# community host, it covers every active community.
#
#   --dry-run        prints the plan summary and deletes nothing.
#   --rehearse       runs every batch as a real run does (the lock, the
#                    timeouts and both deletes), then rolls it back. It prints
#                    what each batch would delete and how long it took, and
#                    fails if a batch failed. It deletes nothing, but the
#                    writer does the delete work, so on a large deployment
#                    rehearse a bounded slice (--max-batches, or a host).
#   --batch-size     the most events in a batch, 1 to 1000 (default 25).
#   --max-mentions   the most event_mentions rows in a batch, 1 to 1000000
#                    (default 5000). Each event takes its event_mentions rows
#                    with it: a 39002 roster or a 13535 archived list mentions
#                    every member it lists, so one row can carry thousands. A
#                    batch closes before the row that would take it over the
#                    limit; a row over the limit on its own goes alone.
#   --max-batches    stops after N batches (default 0, no limit). A run that
#                    stops there leaves candidates, reports them, and succeeds
#                    unless a batch failed; run it again to go on.
#   --pause          seconds to wait between batches (default 0), for example
#                    0.5, to bound the write rate and replica lag.
#
# It prints one line per batch on stderr, and a summary on stdout. Watch
# replica lag. LOCK_TIMEOUT (default 5s) and STATEMENT_TIMEOUT (default 60s)
# apply to each batch. The script needs psql.
set -euo pipefail

usage() {
    echo "usage: $0 [--dry-run | --rehearse] [--batch-size N] [--max-mentions N]" \
        "[--max-batches N] [--pause SECONDS] <relay pubkey hex> [community host]" >&2
    exit 2
}

# Fails unless $2 is a whole number from $3 to $4.
check_count() {
    # No leading zero: bash reads 08 as a bad octal number.
    [[ $2 =~ ^(0|[1-9][0-9]*)$ ]] && (($2 >= $3 && $2 <= $4)) || {
        echo "$1 must be $3 to $4" >&2
        exit 2
    }
}

dry_run=false
rehearse=false
batch_size=25
max_mentions=5000
max_batches=0
pause=0
while [[ $# -gt 0 ]]; do
    case $1 in
    --dry-run) dry_run=true; shift ;;
    --rehearse) rehearse=true; shift ;;
    --batch-size) [[ $# -ge 2 ]] || usage; batch_size=$2; shift 2 ;;
    --max-mentions) [[ $# -ge 2 ]] || usage; max_mentions=$2; shift 2 ;;
    --max-batches) [[ $# -ge 2 ]] || usage; max_batches=$2; shift 2 ;;
    --pause) [[ $# -ge 2 ]] || usage; pause=$2; shift 2 ;;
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
if $dry_run && $rehearse; then
    echo "--dry-run and --rehearse do not go together" >&2
    exit 2
fi
check_count --batch-size "$batch_size" 1 1000
check_count --max-mentions "$max_mentions" 1 1000000
check_count --max-batches "$max_batches" 0 100000000
[[ $pause =~ ^[0-9]+(\.[0-9]+)?$ ]] || {
    echo "--pause must be a number of seconds" >&2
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

end_tx=COMMIT
verb=deleted
if $rehearse; then
    end_tx=ROLLBACK
    verb="would delete"
fi

plan=$(mktemp)
trap 'rm -f "$plan"' EXIT
"${psql_base[@]}" -v list=1 -A -t -F '|' -f "$plan_sql" >"$plan"

read -r listed listed_mentions listed_communities < <(
    awk -F'|' '!($1 in seen) { seen[$1] = 1; n++ } { m += $4 } END { print NR, m + 0, n + 0 }' "$plan"
)
limits="batches of up to $batch_size events and $max_mentions event_mentions rows"
((max_batches == 0)) || limits+=", at most $max_batches batches"
[[ $pause =~ ^0+(\.0+)?$ ]] || limits+=", $pause s apart"
$rehearse && limits+="; rehearsal, every batch rolls back"
echo "listed $listed candidates with $listed_mentions event_mentions rows" \
    "in $listed_communities communities; $limits" >&2

deleted=0
mentions=0
batches=0
skipped_communities=0
failed_communities=0
limit_hit=false
SECONDS=0

# Deletes the rows in the batch arrays, then commits, or rolls back when
# rehearsing. Prints "<active> <events> <mentions> <milliseconds>".
run_batch() {
    psql "$DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -A -t -F ' ' \
        -v relay_pubkey="$relay_pubkey" -v community_id="$batch_community" \
        -v created_ats="{$(IFS=,; echo "${batch_created[*]}")}" \
        -v ids="{$(IFS=,; echo "${batch_ids[*]}")}" \
        -v lock_timeout="$lock_timeout" -v statement_timeout="$statement_timeout" \
        -v end_tx="$end_tx" <<'SQL'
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
-- now() is the start of the transaction, so the time includes the lock wait.
SELECT EXISTS (SELECT 1 FROM active),
       (SELECT count(*) FROM gone),
       (SELECT count(*) FROM gone_mentions),
       round(extract(epoch FROM clock_timestamp() - now()) * 1000)::bigint;
:end_tx;
SQL
}

batch_community=
batch_created=()
batch_ids=()
batch_mentions=0
stopped_community=

flush_batch() {
    [[ ${#batch_ids[@]} -gt 0 ]] || return 0
    local result active events gone_mentions ms status=0
    if ((batches > 0)) && [[ ! $pause =~ ^0+(\.0+)?$ ]]; then
        sleep "$pause"
    fi
    batches=$((batches + 1))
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
    batch_mentions=0
    if ((max_batches > 0 && batches >= max_batches)); then
        limit_hit=true
    fi
    [[ $status -eq 0 ]] || return 0
    read -r active events gone_mentions ms <<<"$result"
    if [[ $active != t ]]; then
        echo "community $batch_community is no longer active; skipping its rows" >&2
        stopped_community=$batch_community
        skipped_communities=$((skipped_communities + 1))
    else
        deleted=$((deleted + events))
        mentions=$((mentions + gone_mentions))
        echo "batch $batches in community $batch_community: $verb $events events" \
            "and $gone_mentions event_mentions rows in $ms ms" \
            "($deleted of $listed events so far)" >&2
    fi
}

while IFS='|' read -r community created_at id row_mentions; do
    [[ $community == "$stopped_community" ]] && continue
    if [[ $community != "$batch_community" ]] ||
        ((${#batch_ids[@]} >= batch_size)) ||
        ((${#batch_ids[@]} > 0 && batch_mentions + row_mentions > max_mentions)); then
        flush_batch
        $limit_hit && break
        [[ $community == "$stopped_community" ]] && continue
        batch_community=$community
    fi
    batch_created+=("\"$created_at\"")
    batch_ids+=("$id")
    batch_mentions=$((batch_mentions + row_mentions))
done <"$plan"
$limit_hit || flush_batch

"${psql_base[@]}" -v list=1 -A -t -F '|' -f "$plan_sql" >"$plan"
remaining=$(($(wc -l <"$plan")))
$rehearse && printf 'rehearsal, every batch rolled back: '
echo "listed $((listed)) candidates; $verb $deleted events and $mentions event_mentions rows;" \
    "skipped $skipped_communities communities that stopped being active" \
    "and $failed_communities with a failed batch;" \
    "remaining candidates $remaining"
echo "ran $batches batches in $SECONDS s"
if $limit_hit; then
    echo "stopped after $batches batches (--max-batches); run it again to go on"
fi
if ((failed_communities > 0)); then
    echo "a batch failed; run it again" >&2
    exit 1
fi
if $rehearse || $limit_hit; then
    exit 0
fi
if [[ $remaining -ne 0 ]]; then
    echo "candidate rows remain; run the script again" >&2
    exit 1
fi
