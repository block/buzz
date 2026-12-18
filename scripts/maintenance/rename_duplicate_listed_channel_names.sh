#!/usr/bin/env bash
# OUT-OF-BAND MAINTENANCE: renames listed channels that share a name in one
# community, so the contract migration's unique index can build.
#
# It reads the renames from plan_duplicate_listed_channel_renames.sql and sends
# each one to the relay as a kind:9002 rename, signed by a relay operator. The
# relay applies a rename the way it applies any other: it refuses a name that
# another listed channel has, and publishes the new kind:39000, so clients
# show the new name. Relays keep serving while it runs.
#
# Run it only after every serving relay enforces the name rule and accepts an
# operator rename. An older relay refuses the rename and can create new
# duplicates.
#
# A rename that fails is reported and skipped: the relay refused it (for
# example, because a channel took the new name meanwhile), or the CLI could
# not reach the relay. At the end the script reads the plan again and fails
# if any rename remains; run it again. If one rename fails on every run
# because another channel holds its new name, rename that channel by hand with
# `buzz channels update --channel=<id> --name=<new name>`. An auth refusal
# (CLI exit code 3) stops the script at once, because every other rename would
# fail the same way.
#
# Usage:
#   DATABASE_URL=postgres://... BUZZ_PRIVATE_KEY=<operator key> \
#     scripts/maintenance/rename_duplicate_listed_channel_names.sh [--dry-run] <community host>
#
# BUZZ_PRIVATE_KEY must belong to a relay operator (RELAY_OPERATOR_PUBKEYS, or
# an `operator` row in relay_operators), not a moderator. The key must also be
# a member of the community: POST /events checks community membership before
# it checks the operator role, so a key that is not a member gets 403
# relay_membership_required. Add it first with
# `RELAY_URL=wss://<community host> buzz-admin add-member --pubkey <npub>`.
# The relay serves only an active, unarchived community, so the script checks
# the community first. For an archived one, it stops (or, with --dry-run, warns):
# unarchive it with `buzz-admin communities unarchive`, then add the member
# (add-member also finds only an unarchived community), run this script, and
# archive it again. For one being deleted, it stops: no rename can land there,
# and its duplicates go when its deletion completes.
#
# With two signers (operator_signer_mode.signers = 2) the relay accepts no
# operator kind:9002 rename. The script then proposes each rename as a
# `channel_rename` operator command with `buzz operator propose
# channel-rename`, sent to BUZZ_OPERATOR_ORIGIN (the relay's
# RELAY_OPERATOR_API_ORIGIN). Each one waits until a second operator runs
# `buzz operator approve <command id>`, which signs and applies the rename,
# archived listed channels included. The key need not be a community member
# then. Run the script again after the approvals to check nothing remains;
# a rename still pending is proposed again under a new id, so cancel stale
# ones with `buzz operator cancel <command id>`.
#
# BUZZ_RELAY_URL defaults to wss://<community host>. It also gives the
# clients' starter channel ids unless BUZZ_STARTER_ORIGIN is set (below), so
# it must be the URL clients use. BUZZ_CLI defaults to `buzz`. The script
# needs psql and python3.
set -euo pipefail

usage() {
    echo "usage: $0 [--dry-run] <community host>" >&2
    exit 2
}

dry_run=false
if [[ ${1:-} == --dry-run ]]; then
    dry_run=true
    shift
fi
[[ $# -eq 1 ]] || usage
host=$1
: "${DATABASE_URL:?set DATABASE_URL}"
if ! $dry_run; then
    : "${BUZZ_PRIVATE_KEY:?set BUZZ_PRIVATE_KEY to a relay operator key}"
fi
relay_url=${BUZZ_RELAY_URL:-wss://$host}
buzz=${BUZZ_CLI:-buzz}
plan_sql="$(cd "$(dirname "$0")" && pwd)/plan_duplicate_listed_channel_renames.sql"

# The script runs while the listed-name migration waits for it, so later
# migrations, the signer-mode table among them, may not have run yet: no
# table means one signer.
query() { psql "$DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -A -t -c "$1"; }
signers=1
if [[ $(query "SELECT to_regclass('public.operator_signer_mode') IS NOT NULL") == t ]]; then
    signers=$(query "SELECT COALESCE((SELECT signers FROM operator_signer_mode), 1)")
fi
if [[ $signers -ge 2 ]] && ! $dry_run; then
    : "${BUZZ_OPERATOR_ORIGIN:?set BUZZ_OPERATOR_ORIGIN: with two signers renames are operator commands}"
fi

# The ids released desktop and mobile apps create their starter channels at:
# UUIDv5 of "starter-channel:v1:<origin>:<slug>" (starter_channel_uuid in
# desktop/src-tauri/src/commands/channels.rs). The origin is the clients'
# relay HTTP origin: BUZZ_STARTER_ORIGIN when set (for a desktop build with
# its own BUZZ_RELAY_HTTP), else the relay URL with wss:// as https:// and
# ws:// as http://, trimmed of whitespace and trailing "/" as desktop does.
# The script prints the ids so they can be checked against a client.
starter=$(python3 -I -c '
import sys, uuid
origin = sys.argv[1].strip().rstrip("/")
if not sys.argv[2]:
    for ws, http in (("wss://", "https://"), ("ws://", "http://")):
        if origin.startswith(ws):
            origin = http + origin[len(ws):]
            break
ns = uuid.UUID("3ce33bea-8f09-5f1b-9c85-8a7d2659e6b0")
ids = [str(uuid.uuid5(ns, "starter-channel:v1:%s:%s" % (origin.strip(), slug)))
       for slug in ("general", "welcome-everyone")]
print(origin)
print("{" + ",".join(ids) + "}")
' "${BUZZ_STARTER_ORIGIN:-$relay_url}" "${BUZZ_STARTER_ORIGIN:-}")
starter_origin=${starter%%$'\n'*}
starter_ids=${starter#*$'\n'}
echo "starter channel ids for $starter_origin (general, welcome-everyone): $starter_ids" >&2

plan=$(mktemp)
trap 'rm -f "$plan"' EXIT

# Every field ends with a NUL byte. Postgres text cannot hold one, so any
# name, with any control character in it, stays one field.
read_plan() {
    psql "$DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -v host="$host" \
        -v starter_ids="$starter_ids" -A -t -z -0 -f "$plan_sql" >"$plan"
}

community_state=$(psql "$DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -v host="$host" \
    -A -t <<'SQL'
SELECT CASE
    WHEN deleted_at IS NOT NULL OR deletion_state <> 'active' THEN 'deleting'
    WHEN archived_at IS NOT NULL THEN 'archived'
    ELSE 'active'
END
FROM communities WHERE host = :'host';
SQL
)
case $community_state in
active) ;;
archived)
    echo "$host is archived, and the relay applies no rename there. Unarchive it" \
        "with \`buzz-admin communities unarchive\`, add this key as a member," \
        "run this script, then archive it again." >&2
    $dry_run || exit 1
    ;;
deleting)
    echo "$host is being deleted, and the relay applies no rename there. Its" \
        "duplicates go when its deletion completes." >&2
    exit 1
    ;;
*)
    echo "no community has host $host" >&2
    exit 1
    ;;
esac

read_plan
# The plan is the loop's stdin, so the CLI reads /dev/null instead.
renamed=0
failed=0
while IFS= read -r -d '' channel && IFS= read -r -d '' name &&
    IFS= read -r -d '' new_name; do
    # --name=value, so a name that starts with "-" is not read as a flag.
    if $dry_run; then
        printf 'would rename %s from %q to %q\n' "$channel" "$name" "$new_name"
        continue
    fi
    status=0
    if [[ $signers -ge 2 ]]; then
        "$buzz" operator --origin="$BUZZ_OPERATOR_ORIGIN" propose channel-rename \
            --community-host="$host" --channel-id="$channel" \
            --expected-name="$name" --new-name="$new_name" </dev/null >/dev/null ||
            status=$?
    else
        BUZZ_RELAY_URL=$relay_url "$buzz" channels update \
            --channel="$channel" --name="$new_name" </dev/null >/dev/null || status=$?
    fi
    if [[ $status -eq 0 && $signers -ge 2 ]]; then
        printf 'proposed renaming %s from %q to %q\n' "$channel" "$name" "$new_name"
        renamed=$((renamed + 1))
    elif [[ $status -eq 0 ]]; then
        printf 'renamed %s from %q to %q\n' "$channel" "$name" "$new_name"
        renamed=$((renamed + 1))
    elif [[ $status -eq 3 ]]; then
        echo "the relay refused the key for $host: it must be a relay operator" \
            "and, with one signer, a member of $host (renamed $renamed before this)" >&2
        exit 1
    else
        printf 'could not rename %s from %q to %q\n' \
            "$channel" "$name" "$new_name" >&2
        failed=$((failed + 1))
    fi
done <"$plan"

$dry_run && exit 0

if [[ $signers -ge 2 ]]; then
    echo "proposed $renamed, failed $failed. Each rename waits for a second" \
        "operator: \`buzz operator list\`, then \`buzz operator approve <id>\`." \
        "Run this script again afterwards to check that none remain."
    [[ $failed -eq 0 ]] || exit 1
    exit 0
fi

read_plan
# Three fields, so three NUL bytes, for each rename.
remaining=$(($(tr -cd '\000' <"$plan" | wc -c) / 3))
echo "renamed $renamed, failed $failed, remaining $remaining"
if [[ $remaining -ne 0 ]]; then
    echo "duplicate listed channel names remain in $host; run the script again" >&2
    exit 1
fi
