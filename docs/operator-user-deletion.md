# Preview, verify and run a user deletion

**Use steps 1–3 on live data. Use steps 4–6 only with a disposable database and versioned test bucket.** The user write gate is unimplemented. The user and their agents can still write during cleanup. Keep the relay online throughout.

Use Bash, `jq` and `buzz-admin`. Load the intended `DATABASE_URL`, `BUZZ_S3_ENDPOINT`, `BUZZ_S3_BUCKET`, region and storage credentials. The preview reads source data and writes workflow history. Configure the deployment's trusted relay signer so both runs cover the same signed records. Set `USER_PUBKEY` (hex or npub) and `REQUESTED_BY`. Run the blocks in one shell. Keep the reports private because they contain row keys and storage identifiers.

## 1. Run read-only with a row file

```bash
set -euo pipefail
umask 077
OUT=$(mktemp -d "${TMPDIR:-/tmp}/user-deletion.XXXXXXXX")
echo "Operator reports in $OUT"
ud() { buzz-admin user-deletions "$@"; }
DELETE_ID=$(ud submit --pubkey "$USER_PUBKEY" --requested-by "$REQUESTED_BY" | jq -er .id)
preview_rc=0
ud run "$DELETE_ID" --read-only --write-row-ids "$OUT/preview.ndjson" > "$OUT/preview-run.json" || preview_rc=$?
```

Each read-only run started from `DELETE_ID` creates a fresh preview of the same saved inventory and needs its own report path. It runs all stages without approval. To inspect it while it runs, read the ID from the first line of its row file with `head -n 1 "$OUT/preview.ndjson" | jq -er .request_id`, then run `buzz-admin user-deletions inspect <UUID>` against the same database.

## 2. Inspect the preview

On completion or exit 3, the result JSON contains the preview ID in `.id`. If the command failed before returning JSON, set `PREVIEW` to the UUID from the error and start with the `ud inspect` line below. An error before preview creation has no new ID.

```bash
PREVIEW=$(jq -er .id "$OUT/preview-run.json")
ud inspect "$PREVIEW" > "$OUT/preview.json"
jq '{target, status, inventory_manifest, stages: [.stage_history[] |
    {stage, target_community_id, status, last_error, result: .metadata_json.result}]}' "$OUT/preview.json"
echo "Preview exit code: $preview_rc"
```

On exit 3, inspect the current stage. If the invocation reached its 100-handler limit, resume the preview and inspect again. If a community is already quiescing or fenced, wait for its deletion to progress before resuming. For a failure, inspect `execution.last_error` and the stage error, fix the cause and observe `next_attempt_at` before retrying. To resume, run `ud run "$PREVIEW" --read-only --write-row-ids "$OUT/preview.ndjson"` and inspect `"$PREVIEW"` again. Preserve a file ending in a partial line and use a new path for subsequent attempts.

## 3. Verify the preview for this user

```bash
jq -e '.status == "completed" and all(.stage_history[]; .status == "completed")' "$OUT/preview.json"
counts() { jq -r 'select(.record != "attempt") |
    [.stage, (.community // "global"), .action] | @tsv' "$@" | LC_ALL=C sort | uniq -c; }
counts "$OUT/preview.ndjson"
```

Check that the original request targets the user and that the preview lists the communities you expect. Review each community's label, relationship and owner counts. If only the user or their direct agents own Garden, expect `would_submit` and zero child requests from the preview. If another owner shares Studio, expect participation cleanup there. Check a sample of selected event keys and storage versions against the source and confirm they still exist. Review any unexpected selection, omission, or shared-file decision before continuing. See the [SQL and storage verification commands](operator-user-deletion-preview.md).

## 4. Approve the deletion and run it with a separate row file

Use the original `DELETE_ID` from step 1. If you switch environments, repeat steps 1–3 there first. Set `APPROVED_BY` to the approving operator. Inspect the original and verify that its inventory digest matches the preview you reviewed.

```bash
ud inspect "$DELETE_ID" > "$OUT/delete-before.json"
jq '{id, target, status, inventory_digest}' "$OUT/delete-before.json"
test "$(jq -er .inventory_digest "$OUT/preview.json")" = "$(jq -er .inventory_digest "$OUT/delete-before.json")"
```

Approve the original inventory and run deletion. For a deletion already in progress, resume it with its existing report.

```bash
DIGEST=$(jq -er .inventory_digest "$OUT/delete-before.json")
ud approve "$DELETE_ID" --approved-by "$APPROVED_BY" --inventory-digest "$DIGEST"
delete_rc=0
ud run "$DELETE_ID" --delete --write-row-ids "$OUT/delete.ndjson" > "$OUT/delete-run.json" || delete_rc=$?
```

## 5. Inspect deletion, including pending communities

```bash
ud inspect "$DELETE_ID" > "$OUT/delete.json"
jq '{status, execution, stages: [.stage_history[] | {stage, target_community_id,
    status, last_error, result: .metadata_json.result, waiting: .metadata_json.waiting}]}' "$OUT/delete.json"
echo "Deletion exit code: $delete_rc"
```

Inspect even on a nonzero exit. A pending owned community can leave the user request `running` with exit 3. Under the `global_cleanup` stage, `metadata_json.waiting.summary.remaining` gives each outstanding observation, its reason and next operator action. Use the child request ID when one is present. Use the [community deletion runbook](operator-community-deletion.md) to configure the community worker (including `REDIS_URL`), approve the child separately and run it. Once the community reaches `tombstone`, repeat the **run and inspect** commands for the same `DELETE_ID` and report path. For a stage limit or failure, use the recovery steps in step 2.

## 6. Verify what finished and tell the user what remains

```bash
counts "$OUT/delete.ndjson"
jq '.stage_history[] | select(.stage == "global_cleanup") |
    (.metadata_json.waiting.summary // .metadata_json.result.summary)' "$OUT/delete.json"
```

Compare the selected records with the preview. Row files record selections before a batch commits, and retries can repeat entries. Use the saved handler results and direct checks for the outcome. For example, repeat the [event lookup](operator-user-deletion-preview.md) for an event selected for removal in Studio. Expect zero matching rows after successful deletion. Verify that an expected retained record or shared storage version still exists. Check pending community requests before reporting deletion of an entire community.

Give the user a plain-language summary of verified removals, retained records and why, skipped work, and anything pending with its next action. A completed request can still list `gate_user` and `global_cleanup` under `skipped_unimplemented`. Global operator roles, listener registrations and feedback can remain. Check the [retention rules](operator-user-account-retention.md) and any separate community retention obligations.

For example, after verifying a partial run: “We removed your membership and the selected messages from Studio. Studio and its shared file remain because other people use them. Garden is waiting for separate community-deletion approval. Global account cleanup is still outstanding.”
