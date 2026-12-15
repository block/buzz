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
# It reads the candidate rows once, then deletes them in batches over one
# psql session. Each batch is one READ COMMITTED transaction over one or more
# communities (--max-communities). It takes the shared community deletion
# lock of each of them, in community order, then deletes their rows, and
# their event_mentions rows, only in the communities that are active and not
# deleted. It deletes a row only if it is still a soft-deleted relay-signed
# row of one of these kinds that no moderation report targets. A row with a
# newer row in its list keeps one, so the batch does not check that again. A
# batch that finds a community not active stops that community; its rows go
# with its deletion. A batch that fails in the database (for example, it
# waits longer than LOCK_TIMEOUT for a lock, or runs longer than
# STATEMENT_TIMEOUT) is rolled back. When it spanned several communities, the
# script runs each of them again alone. When a batch in one community fails,
# the script reports it, skips the rest of that community, and goes on with
# the others. If the psql session ends (it cannot reach the database, or the
# connection drops), it stops.
#
# Batch size adapts to load: after each batch the script resizes the next one
# so that it takes about --target-ms in the database. A batch slower than the
# target shrinks the next (to as little as a tenth); a full batch faster than
# the target grows it (by at most half). --batch-size sets the first batch,
# and --max-batch-size and --max-mentions cap every batch.
#
# At the end it reads the plan again and fails if a candidate row remains
# (for example, one an old relay soft-deleted during the run); run it again.
# It is safe to stop and rerun at any point.
#
# PLAN_DATABASE_URL, if set, is where the plan is read (the list at the
# start, the count at the end, and --dry-run); batches always run on
# DATABASE_URL. On a large deployment, point it at a reader: the plan scans
# every relay-signed list row and counts their event_mentions rows, which
# can take minutes. A reader is safe because each batch checks every row
# again on the writer, and a row stays superseded: the newer row in its list
# is never one this script deletes. Replica lag can leave a just-deleted row
# in the closing count; run it again.
#
# Usage:
#   DATABASE_URL=postgres://... [PLAN_DATABASE_URL=postgres://...] \
#     scripts/maintenance/delete_superseded_relay_lists.sh \
#     [--dry-run | --rehearse] [--batch-size N] [--max-batch-size N] \
#     [--max-mentions N] [--max-communities N] [--target-ms MS] \
#     [--max-batches N] [--pause SECONDS] <relay pubkey, 64 hex> [community host]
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
#   --batch-size     the events in the first batch, 1 to --max-batch-size
#                    (default 25). With --target-ms 0, every batch.
#   --max-batch-size the most events in any batch, 1 to 1000 (default 1000).
#   --max-mentions   the most event_mentions rows in any batch, 1 to 1000000
#                    (default 5000). Each event takes its event_mentions rows
#                    with it: a 39002 roster or a 13535 archived list mentions
#                    every member it lists, so one row can carry thousands. A
#                    batch closes before the row that would take it over its
#                    limit; a row over the limit on its own goes alone.
#   --max-communities the most communities in any batch, 1 to 1000 (default
#                    100). Each batch costs a round trip and a commit, so on a
#                    deployment with many small communities, filling a batch
#                    from several of them cuts the run time. 1 keeps every
#                    batch in one community.
#   --target-ms      the database time to aim each batch at, in milliseconds,
#                    0 to 60000 (default 500). The time runs from the start of
#                    the transaction, so it includes the lock wait. 0 keeps
#                    every batch at --batch-size events and --max-mentions
#                    event_mentions rows.
#   --max-batches    stops after N batches (default 0, no limit). A run that
#                    stops there leaves candidates, reports them, and succeeds
#                    unless a batch failed; run it again to go on.
#   --pause          seconds to wait between batches (default 0), for example
#                    0.5, to bound the write rate and replica lag.
#
# It prints one line per batch on stderr, a line each time the batch size
# changes, and a summary on stdout. Watch replica lag. LOCK_TIMEOUT (default
# 5s) and STATEMENT_TIMEOUT (default 60s) apply to each batch. The script
# needs psql.
set -euo pipefail

usage() {
    echo "usage: $0 [--dry-run | --rehearse] [--batch-size N] [--max-batch-size N]" \
        "[--max-mentions N] [--max-communities N] [--target-ms MS] [--max-batches N]" \
        "[--pause SECONDS]" \
        "<relay pubkey hex> [community host]" >&2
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
max_batch_size=1000
max_mentions=5000
max_communities=100
target_ms=500
max_batches=0
pause=0
while [[ $# -gt 0 ]]; do
    case $1 in
    --dry-run) dry_run=true; shift ;;
    --rehearse) rehearse=true; shift ;;
    --batch-size) [[ $# -ge 2 ]] || usage; batch_size=$2; shift 2 ;;
    --max-batch-size) [[ $# -ge 2 ]] || usage; max_batch_size=$2; shift 2 ;;
    --max-mentions) [[ $# -ge 2 ]] || usage; max_mentions=$2; shift 2 ;;
    --max-communities) [[ $# -ge 2 ]] || usage; max_communities=$2; shift 2 ;;
    --target-ms) [[ $# -ge 2 ]] || usage; target_ms=$2; shift 2 ;;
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
check_count --max-batch-size "$max_batch_size" 1 1000
check_count --batch-size "$batch_size" 1 "$max_batch_size"
check_count --max-mentions "$max_mentions" 1 1000000
check_count --max-communities "$max_communities" 1 1000
check_count --target-ms "$target_ms" 0 60000
check_count --max-batches "$max_batches" 0 100000000
[[ $pause =~ ^[0-9]+(\.[0-9]+)?$ ]] || {
    echo "--pause must be a number of seconds" >&2
    exit 2
}
: "${DATABASE_URL:?set DATABASE_URL}"
plan_url=${PLAN_DATABASE_URL:-$DATABASE_URL}
lock_timeout=${LOCK_TIMEOUT:-5s}
statement_timeout=${STATEMENT_TIMEOUT:-60s}
plan_sql="$(cd "$(dirname "$0")" && pwd)/plan_superseded_relay_list_deletes.sql"
# created_at goes out and back in as text, so fix its format.
export PGTZ=UTC PGDATESTYLE=ISO

psql_base=(psql "$plan_url" -X -q -v ON_ERROR_STOP=1 -v relay_pubkey="$relay_pubkey")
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

work=$(mktemp -d)
plan=$work/plan
session_pid=
# Closing the session's input ends psql; then wait for it.
cleanup() {
    exec 3>&- 4<&-
    [[ -z $session_pid ]] || wait "$session_pid" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT
# A write to a session that has ended fails instead of killing the script.
trap '' PIPE
"${psql_base[@]}" -v list=1 -A -t -F '|' -f "$plan_sql" >"$plan"

read -r listed listed_mentions listed_communities < <(
    awk -F'|' '!($1 in seen) { seen[$1] = 1; n++ } { m += $4 } END { print NR, m + 0, n + 0 }' "$plan"
)
if ((target_ms > 0)); then
    limits="batches aim at $target_ms ms each, starting at $batch_size events and"
    limits+=" $max_mentions event_mentions rows, never over $max_batch_size events"
else
    limits="batches of up to $batch_size events and $max_mentions event_mentions rows"
fi
limits+=", in up to $max_communities communities"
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
# The limits of the next batch; adapt_batch changes them.
size_limit=$batch_size
mention_limit=$max_mentions
SECONDS=0

# One psql session runs every batch: a new connection per batch costs more
# than a small batch does. ON_ERROR_STOP is off, so a failed batch rolls back
# and the session goes on; the batch prints "failed" for the script to see.
start_session() {
    mkfifo "$work/in" "$work/out"
    psql "$DATABASE_URL" -X -q -A -t -F ' ' -v ON_ERROR_STOP=0 \
        -v relay_pubkey="$relay_pubkey" \
        -v lock_timeout="$lock_timeout" -v statement_timeout="$statement_timeout" \
        -v end_tx="$end_tx" <"$work/in" >"$work/out" &
    session_pid=$!
    exec 3>"$work/in" 4<"$work/out"
}

# The session reports a batch with an optional "result <events> <mentions>
# <milliseconds> <inactive communities, comma-separated, or ->" line, an
# optional "failed" line, then "end". :communities lists the batch's
# communities in order; :row_communities, :created_ats and :ids list its rows.
read -r -d '' batch_sql <<'SQL' || true
BEGIN ISOLATION LEVEL READ COMMITTED;
SET LOCAL lock_timeout = :'lock_timeout';
SET LOCAL statement_timeout = :'statement_timeout';
-- One lock at a time, in community order.
SELECT count(*) AS locked FROM (
    SELECT pg_advisory_xact_lock_shared(
        hashtextextended('buzz-community-deletion:' || c::text, 0)
    )
    FROM unnest(:'communities'::uuid[]) WITH ORDINALITY AS l(c, n)
    ORDER BY n
) AS l \gset
\if :ERROR
\else
-- The ANY arrays let the planner prune partitions and seek the primary key;
-- the IN list keeps the delete to the listed (community, created_at, id)
-- rows.
WITH active AS (
    SELECT id FROM communities
    WHERE id = ANY (:'communities'::uuid[])
      AND deletion_state = 'active' AND deleted_at IS NULL
),
batch AS (
    SELECT k.community_id, k.created_at, decode(k.id, 'hex') AS id
    FROM unnest(:'row_communities'::uuid[], :'created_ats'::timestamptz[], :'ids'::text[])
        AS k(community_id, created_at, id)
),
gone AS (
    DELETE FROM events e
    WHERE e.community_id = ANY (ARRAY(SELECT id FROM active))
      AND e.created_at = ANY (:'created_ats'::timestamptz[])
      AND e.id = ANY (ARRAY(SELECT id FROM batch))
      AND (e.community_id, e.created_at, e.id) IN (SELECT community_id, created_at, id FROM batch)
      AND e.kind IN (13534, 13535, 39000, 39001, 39002)
      AND e.pubkey = decode(:'relay_pubkey', 'hex')
      AND e.deleted_at IS NOT NULL
      AND NOT EXISTS (
          SELECT 1 FROM moderation_reports mr
          WHERE mr.community_id = e.community_id AND mr.target_event_id = e.id
      )
    RETURNING e.community_id, e.id
),
gone_mentions AS (
    DELETE FROM event_mentions m
    USING gone
    WHERE m.community_id = gone.community_id AND m.event_id = gone.id
    RETURNING 1
)
-- now() is the start of the transaction, so the time includes the lock waits.
SELECT 'result',
       (SELECT count(*) FROM gone),
       (SELECT count(*) FROM gone_mentions),
       round(extract(epoch FROM clock_timestamp() - now()) * 1000)::bigint,
       coalesce((
           SELECT string_agg(c::text, ',' ORDER BY n)
           FROM unnest(:'communities'::uuid[]) WITH ORDINALITY AS l(c, n)
           WHERE c NOT IN (SELECT id FROM active)
       ), '-');
\endif
\if :ERROR
\echo failed
\endif
-- After a failed statement, COMMIT rolls back too.
:end_tx;
\if :ERROR
\echo failed
\endif
\echo end
SQL

# Stops the script once the psql session has ended.
session_ended() {
    local status=0
    wait "$session_pid" || status=$?
    session_pid=
    echo "the psql session ended (exit $status) in a batch from community" \
        "${batch_communities[0]}; stopping" >&2
    exit 1
}

# Runs the rows in the batch arrays in the session, and commits, or rolls
# back when rehearsing. Sets result to "<events> <mentions> <milliseconds>
# <inactive communities>", or to nothing when the batch failed.
run_batch() {
    local line failed=false
    result=
    {
        printf "\\\\set communities '{%s}'\n" "$(IFS=,; echo "${batch_communities[*]}")"
        printf "\\\\set row_communities '{%s}'\n" "$(IFS=,; echo "${batch_row_communities[*]}")"
        printf "\\\\set created_ats '{%s}'\n" "$(IFS=,; echo "${batch_created[*]}")"
        printf "\\\\set ids '{%s}'\n" "$(IFS=,; echo "${batch_ids[*]}")"
        printf '%s\n' "$batch_sql"
    } >&3 2>/dev/null || session_ended
    while :; do
        IFS= read -r line <&4 || session_ended
        case $line in
        "result "*) result=${line#result } ;;
        failed) failed=true ;;
        end) break ;;
        esac
    done
    ! $failed || result=
}

# After a batch of $1 events and $2 milliseconds, resizes the next batch to
# take about target_ms. $3 is true when the batch was full, that is when a
# limit, not the end of its community, closed it.
adapt_batch() {
    ((target_ms > 0)) || return 0
    local events=$1 ms=$2 full=$3 size=$size_limit mention=$mention_limit
    ((ms > 0)) || ms=1
    if ((ms > target_ms)); then
        size=$((size_limit * target_ms / ms))
        mention=$((mention_limit * target_ms / ms))
        ((size >= size_limit / 10)) || size=$((size_limit / 10))
        ((mention >= mention_limit / 10)) || mention=$((mention_limit / 10))
    elif $full && ((events > 0)); then
        size=$((size_limit * target_ms / ms))
        mention=$((mention_limit * target_ms / ms))
        ((size <= size_limit * 3 / 2)) || size=$((size_limit * 3 / 2))
        ((mention <= mention_limit * 3 / 2)) || mention=$((mention_limit * 3 / 2))
        ((size > size_limit)) || size=$((size_limit + 1))
        ((mention > mention_limit)) || mention=$((mention_limit + 1))
    fi
    ((size >= 1)) || size=1
    ((size <= max_batch_size)) || size=$max_batch_size
    ((mention >= 1)) || mention=1
    ((mention <= max_mentions)) || mention=$max_mentions
    if ((size != size_limit || mention != mention_limit)); then
        size_limit=$size
        mention_limit=$mention
        echo "batch size now up to $size_limit events and $mention_limit" \
            "event_mentions rows (the last batch took $ms ms; target $target_ms ms)" >&2
    fi
}

batch_communities=()
batch_row_communities=()
batch_created=()
batch_ids=()
batch_mentions=0
batch_full=false
stopped_community=
result=

# Reports that the batch in community $1 alone failed, and skips the rest of
# that community.
community_failed() {
    echo "a batch in community $1 failed (see the psql error above);" \
        "skipping its rows" >&2
    stopped_community=$1
    failed_communities=$((failed_communities + 1))
}

# Runs the batch arrays once and reports the result; leaves result empty when
# the batch failed.
run_and_report() {
    local events gone_mentions ms inactive community where gone_list
    batches=$((batches + 1))
    run_batch
    [[ -n $result ]] || return 0
    read -r events gone_mentions ms inactive <<<"$result"
    if [[ $inactive != - ]]; then
        IFS=, read -r -a gone_list <<<"$inactive"
        for community in "${gone_list[@]}"; do
            echo "community $community is no longer active; skipping its rows" >&2
            # The plan orders rows by community, so only the batch's last
            # community can have rows after it.
            stopped_community=$community
            skipped_communities=$((skipped_communities + 1))
        done
        ((${#gone_list[@]} < ${#batch_communities[@]})) || return 0
    fi
    deleted=$((deleted + events))
    mentions=$((mentions + gone_mentions))
    if ((${#batch_communities[@]} == 1)); then
        where="community ${batch_communities[0]}"
    else
        where="${#batch_communities[@]} communities, ${batch_communities[0]} to"
        where+=" ${batch_communities[${#batch_communities[@]} - 1]}"
    fi
    echo "batch $batches in $where: $verb $events events" \
        "and $gone_mentions event_mentions rows in $ms ms" \
        "($deleted of $listed events so far)" >&2
    adapt_batch "$events" "$ms" "$batch_full"
}

# After a batch over several communities failed, runs each community's rows
# alone, so that one community that cannot go does not hold back the rest.
run_each_alone() {
    local rows_c=("${batch_row_communities[@]}") rows_t=("${batch_created[@]}")
    local rows_i=("${batch_ids[@]}") n=${#batch_ids[@]} i=0
    echo "a batch over ${#batch_communities[@]} communities failed (see the psql" \
        "error above); running each of them alone" >&2
    batch_full=false
    while ((i < n)); do
        batch_communities=("${rows_c[i]}")
        batch_row_communities=()
        batch_created=()
        batch_ids=()
        while ((i < n)) && [[ ${rows_c[i]} == "${batch_communities[0]}" ]]; do
            batch_row_communities+=("${rows_c[i]}")
            batch_created+=("${rows_t[i]}")
            batch_ids+=("${rows_i[i]}")
            i=$((i + 1))
        done
        run_and_report
        [[ -n $result ]] || community_failed "${batch_communities[0]}"
    done
}

flush_batch() {
    [[ ${#batch_ids[@]} -gt 0 ]] || return 0
    if ((batches > 0)) && [[ ! $pause =~ ^0+(\.0+)?$ ]]; then
        sleep "$pause"
    fi
    [[ -n $session_pid ]] || start_session
    run_and_report
    if [[ -z $result ]]; then
        if ((${#batch_communities[@]} > 1)); then
            run_each_alone
        else
            community_failed "${batch_communities[0]}"
        fi
    fi
    batch_communities=()
    batch_row_communities=()
    batch_created=()
    batch_ids=()
    batch_mentions=0
    if ((max_batches > 0 && batches >= max_batches)); then
        limit_hit=true
    fi
}

# A batch closes at its event or event_mentions limit (a full batch), or
# before a community past --max-communities, or at the end of the plan.
last_community=
while IFS='|' read -r community created_at id row_mentions; do
    [[ $community == "$stopped_community" ]] && continue
    if ((${#batch_ids[@]} > 0)); then
        batch_full=false
        close=false
        if ((${#batch_ids[@]} >= size_limit || batch_mentions + row_mentions > mention_limit)); then
            batch_full=true
            close=true
        elif [[ $community != "$last_community" ]] &&
            ((${#batch_communities[@]} >= max_communities)); then
            close=true
        fi
        if $close; then
            flush_batch
            $limit_hit && break
            [[ $community == "$stopped_community" ]] && continue
        fi
    fi
    if [[ ${#batch_ids[@]} -eq 0 || $community != "$last_community" ]]; then
        batch_communities+=("$community")
    fi
    last_community=$community
    batch_row_communities+=("$community")
    batch_created+=("\"$created_at\"")
    batch_ids+=("$id")
    batch_mentions=$((batch_mentions + row_mentions))
done <"$plan"
batch_full=false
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
