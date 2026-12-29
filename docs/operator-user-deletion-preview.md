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

Reconcile the counts with each handler's result. Content and account report selected items. A profile archive snapshot replacement occupies one line and counts as two writes. The default media preview reports one decision per file hash. A `delete` decision marks a candidate. Execution rebuilds the candidate list and keeps a file if an upload receipt or the final database check identifies another uploader. With full S3 discovery enabled, it also reports versions. Count those entries separately and compare their object keys and version IDs with the versioned bucket. In a seeded test, compare the selected keys and actions with the fixture expectations to catch missing or extra records.

If you have a verified reference file from the same fixture and bucket, set `EXPECTED_ROWS` to its path. You can concatenate verified per-step NDJSON files to produce that reference. Compare every entry, keeping duplicate counts and ignoring only the IDs generated for each run. An empty diff means the keys, proposed actions, communities, media versions, and stage names all match.

```bash
jq -cS 'select(.record != "attempt") | del(.request_id, .stage_id)' "$EXPECTED_ROWS" | LC_ALL=C sort > "$OUT/expected.sorted"
jq -cS 'select(.record != "attempt") | del(.request_id, .stage_id)' "$OUT/preview.ndjson" | LC_ALL=C sort > "$OUT/actual.sorted"
diff -u "$OUT/expected.sorted" "$OUT/actual.sorted"
```

## Check ownership and expected survivors

Choose examples from the requester’s case or another independent source before looking them up in the completed report. In a community expected to survive, pick an ordinary message by the target user or their directly owned agent and an unrelated message by another user. For each, set `COMMUNITY_ID` and `EVENT_ID` (hex) from that source. Run the SQL in the deployment’s authorized read-only database session. The examples use [psql](https://www.postgresql.org/docs/current/app-psql.html) with the read-only connection in `READONLY_DATABASE_URL`.

```bash
psql "$READONLY_DATABASE_URL" -X -v ON_ERROR_STOP=1 -v community="$COMMUNITY_ID" -v event_id="$EVENT_ID" <<'SQL'
SELECT e.created_at, e.kind, encode(e.pubkey, 'hex') AS author_hex,
       encode(u.agent_owner_pubkey, 'hex') AS owner_in_community_hex
FROM events AS e
LEFT JOIN users AS u ON u.community_id = e.community_id AND u.pubkey = e.pubkey
WHERE e.community_id = :'community'::uuid AND e.id = decode(:'event_id', 'hex');
SQL

jq -c --arg community "$COMMUNITY_ID" --arg id "$EVENT_ID" '
  select(.stage == "purge_content" and .community == $community and
         .table == "events" and .key.id == $id) | {action, key}' "$OUT/preview.ndjson"
```

Confirm both messages exist and their authors match the expected keys. For an agent, compare the owner in that community with the target’s verified hex key. The target message should have a `would_delete` or `would_scrub` entry with the same timestamp as the database row. The [content rules](operator-user-deletion-executor.md#content-batches) explain when an event becomes a tombstone to preserve replies or reactions. The unrelated message should return a database row and no matching report entry. Investigate a missing target or an unexpected selection.

For a shared upload, set `FILE_HASH` to a SHA-256 known to have been uploaded by both the target and someone outside the deletion scope. Query claims across communities and compare them with the file-level decision.

```bash
psql "$READONLY_DATABASE_URL" -X -v ON_ERROR_STOP=1 -v hash="$FILE_HASH" <<'SQL'
WITH claims AS (
    SELECT community_id, pubkey, 'uploader row' AS source
    FROM media_uploaders WHERE sha256 = :'hash'
    UNION
    SELECT community_id, actor_pubkey, 'upload audit' AS source
    FROM audit_log WHERE action = 'media_uploaded' AND object_id = :'hash'
)
SELECT c.source, c.community_id, encode(c.pubkey, 'hex') AS uploader_hex,
       encode(u.agent_owner_pubkey, 'hex') AS owner_in_community_hex
FROM claims AS c
LEFT JOIN users AS u ON u.community_id = c.community_id AND u.pubkey = c.pubkey;
SQL

jq -c --arg hash "$FILE_HASH" '
  select(.stage == "purge_media" and .file_hash == $hash and .version == null) |
  {file_hash, action, uploader_action}' "$OUT/preview.ndjson"
```

An independently confirmed outside uploader protects the shared file. Expect `keep` for the file and `remove_target_claims` for the target’s uploader rows. If the SQL does not explain the decision, check the storage upload claims described in the [media discovery rules](operator-user-deletion-executor.md#media-discovery-and-remaining-limits). Record unresolved ownership or a missing example in the case.

To verify one of that file’s versions, use the deployment’s read-only storage role and the preview’s bucket, endpoint and region. The [AWS CLI version lookup](https://docs.aws.amazon.com/cli/latest/reference/s3api/list-object-versions.html) covers object versions and delete markers. A match prints `true`. If the report has no version for this hash, record that the version check was unavailable.

```bash
version=$(jq -cn --arg hash "$FILE_HASH" 'first(inputs | select(.stage == "purge_media" and .file_hash == $hash and .version != null) | .version)' "$OUT/preview.ndjson")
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
