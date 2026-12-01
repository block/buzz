# Verify a user-deletion preview against source records

Start with the [operator runbook](operator-user-deletion.md) to submit, run and inspect the preview. Use these checks at step 3 with the same private output directory.

If the preview paused at `wait_for_draining` with exit code 3, wait for the blocking upload ticket to clear. Resume with the **preview ID** and the same row report, then inspect that preview again before verifying the rows.

For a completed single-invocation preview, check every line against the saved stage history and print counts grouped by stage, community, and proposed action. For a resumed preview, pass the row files in invocation order in place of `"$OUT/preview.ndjson"`. Files from failed attempts can contain repeated proposals.

```bash
jq -en --slurpfile inspection "$OUT/preview.json" '
  $inspection[0] as $i |
  ($i.stage_history | INDEX(.id)) as $stages |
  $i.status == "completed" and all($i.stage_history[]; .status == "completed") and
  all(inputs | select(.record != "attempt"); . as $r | $stages[$r.stage_id] as $s |
    $s != null and $r.mode == "read-only" and $r.request_id == $i.id and
    $r.stage == $s.stage and $r.community == $s.target_community_id and
    (if $r.stage == "delete_owned_community" then
       $r.action == "would_submit" and $r.community_id == $s.metadata_json.result.community_id
       and ($r | has("child_request_id") | not)
     else true end))' "$OUT/preview.ndjson"

jq -r 'select(.record != "attempt") | [.stage, (.community // "global"), .action] | @tsv' "$OUT/preview.ndjson" | sort | uniq -c
jq '.stage_history[] | {stage, target_community_id, result: .metadata_json.result}' "$OUT/preview.json"
```

Reconcile the counts with each handler's result. Content and account report selected items. A profile archive snapshot replacement occupies one line and counts as two writes. For media, count file decisions separately from version entries. Check selected hashes, object keys, and version IDs against the versioned bucket. In a seeded test, compare the selected keys and actions with the fixture expectations to catch missing or extra records.

If you have a verified reference file from the same fixture and bucket, set `EXPECTED_ROWS` to its path. You can concatenate verified per-step NDJSON files to produce that reference. Compare every entry, keeping duplicate counts and ignoring only the IDs generated for each run. An empty diff means the keys, proposed actions, communities, media versions, and stage names all match.

```bash
jq -cS 'select(.record != "attempt") | del(.request_id, .stage_id)' "$EXPECTED_ROWS" | LC_ALL=C sort > "$OUT/expected.sorted"
jq -cS 'select(.record != "attempt") | del(.request_id, .stage_id)' "$OUT/preview.ndjson" | LC_ALL=C sort > "$OUT/actual.sorted"
diff -u "$OUT/expected.sorted" "$OUT/actual.sorted"
```

For example, to spot-check a content event with `psql`, use the full key and community from the file. For a fixture containing a selected event, this should return `1`.

```bash
event=$(jq -cn 'first(inputs | select(.stage == "purge_content" and .table == "events"))' "$OUT/preview.ndjson")
if [[ -n "$event" ]]; then
  psql "$DATABASE_URL" -XAt -v ON_ERROR_STOP=1 \
    -v community="$(jq -r '.community' <<< "$event")" \
    -v event_id="$(jq -r '.key.id' <<< "$event")" \
    -v created_at="$(jq -r '.key.created_at' <<< "$event")" <<'SQL'
SELECT count(*) FROM events
WHERE community_id = :'community'::uuid AND id = decode(:'event_id', 'hex')
  AND created_at = :'created_at'::timestamptz;
SQL
fi
```

To spot-check a storage version, configure the AWS CLI for the same bucket, credentials, and region as the preview. This lookup covers both object versions and delete markers. A match prints `true`.

```bash
version=$(jq -cn 'first(inputs | select(.stage == "purge_media" and .version != null) | .version)' "$OUT/preview.ndjson")
if [[ -n "$version" ]]; then
  aws --endpoint-url "$BUZZ_S3_ENDPOINT" s3api list-object-versions \
    --bucket "$BUZZ_S3_BUCKET" --prefix "$(jq -r '.key' <<< "$version")" --output json |
    jq -e --argjson v "$version" '
      (if $v.kind == "delete_marker" then .DeleteMarkers else .Versions end) |
      any(.[]?; .Key == $v.key and .VersionId == $v.version_id and
          ($v.kind == "delete_marker" or .Size == $v.size))'
fi
```

## Repeat on a fresh disposable fixture

For a fresh test, create a separate database from a seeded local fixture. The following copy omits data from the deletion workflow tables, including fences, and preserves the original database and its history. Set the libpq connection variables (`PGHOST`, `PGPORT`, `PGUSER`, and authentication) for the local test server and `FIXTURE_DB` to the source database name. Use the fixture's versioned test bucket.

```bash
set -euo pipefail
umask 077
PREVIEW_DB="user_preview_$(date +%Y%m%d%H%M%S)"
dump_dir=$(mktemp -d)
pg_dump --format=custom --exclude-table-data='public.*_deletion_*' \
  --file="$dump_dir/fixture.dump" "$FIXTURE_DB"
createdb "$PREVIEW_DB"
pg_restore --exit-on-error --no-owner --no-acl --dbname="$PREVIEW_DB" "$dump_dir/fixture.dump"
export DATABASE_URL="postgresql:///$PREVIEW_DB"
```

Run steps 1–3 of the [operator runbook](operator-user-deletion.md) against the copy. In an isolated fixture you can also verify that the preview left the child request table empty, even when the user owns communities.

```bash
psql "$DATABASE_URL" -XAt -v ON_ERROR_STOP=1 -c 'SELECT count(*) FROM community_deletion_requests'
```

See [workflow execution and recovery](operator-user-deletion-executor.md) for retry behavior, handler scopes, and destructive-mode limitations.
