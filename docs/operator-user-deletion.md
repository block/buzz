# Preview, verify and run a user deletion

**Use steps 1–3 on live data. Use steps 4–6 only with a disposable database and versioned test bucket.** The user write gate is unimplemented. The user and their agents can still write during cleanup. Keep the relay online throughout.

## What changed in submit and run

Previously the operator submitted a read-only request, then submitted the same user again for deletion. Each submission discovered its own inventory. Now **submit the user once**. Save the original ID as `DELETE_ID`. Each read-only run from that ID creates a preview with its own ID, stage history and row report. The preview uses the original's saved community inventory and digest.

| Operator action | Which ID to use | What you can inspect afterward |
| --- | --- | --- |
| Submit the user | Save `.id` from `submit` as `DELETE_ID` | The new original is `inventoried`. It holds the target, requester, inventory and digest. Its stage history is empty. |
| Preview the full workflow | Pass `DELETE_ID` to `run --read-only`. Save the returned `.id` as `PREVIEW`. | `inspect PREVIEW` shows that preview's stages, results and errors. The preview needs no approval and leaves the user's data in place. |
| Resume a stopped preview | Pass **that preview's ID** to `run --read-only` | The worker continues from its saved progress. Existing read-only IDs from the earlier submission flow also work here. |
| Start a second preview | Pass **the original ID** to `run --read-only` with a fresh report path | The second preview gets another UUID and independent history. You can still inspect the first one. |
| Approve and delete on disposable data | A second person approves `DELETE_ID` and its digest. The requester runs `DELETE_ID` with `--delete`. | `inspect DELETE_ID` shows the approval and actual deletion stages. A retry uses this same original ID. |

For example, suppose Alice belongs to Studio and owns Garden. Submission saves those communities and her relationship to each. If the preview selects ten Studio messages, its row file identifies those messages and its stage history records the handler result. Inspecting the original immediately afterward still shows zero deletion stages. The digest covers the saved inventory. Each run selects matching rows from the data present when its handlers run, so later writes can change which messages appear in the next report.

## Choose where to run the CLI

Use Bash and local `jq`. Set `USER_PUBKEY` to the verified hex key or npub and `REQUESTED_BY` to your operator identity. Create a private directory on your workstation for this run. For live data, set `CASE_DIR` to your restricted evidence location. A disposable test can use the default temporary directory. Reports contain row keys and storage identifiers.

```bash
set -euo pipefail
umask 077
OUT=$(mktemp -d "${CASE_DIR:-${TMPDIR:-/tmp}}/user-deletion.XXXXXXXX")
echo "Operator reports in $OUT"
```

**Configured shell.** Load the intended `DATABASE_URL`, `BUZZ_S3_ENDPOINT`, `BUZZ_S3_BUCKET`, region, storage credentials and trusted relay signer. The preview writes workflow history and reads source data. Use the same signer during verification and deletion.

```bash
ud() { buzz-admin user-deletions "$@"; }
ROW_DIR=$OUT
```

**Kubernetes relay pod.** Authenticate with your deployment's operator access procedure. Use the context, namespace and Helm release for the environment named in the case. Confirm that the deployed CLI supports previews from the original ID and that its database migrations are current. In your workstation shell, list the relay pods and select a Ready pod.

```bash
: "${CTX:?Set the Kubernetes context}" "${NS:?Set the namespace}" "${RELEASE:?Set the Helm release}"
k() { kubectl --context "$CTX" --namespace "$NS" "$@"; }
k get pods -l "app.kubernetes.io/component=relay,app.kubernetes.io/instance=$RELEASE"
read -rp 'Ready relay pod name: ' POD
relay() { k exec "$POD" -c relay -- "$@"; }
ud() { relay /usr/local/bin/buzz-admin user-deletions "$@"; }
ud run --help
ROW_DIR=$(relay mktemp -d /tmp/user-deletion.XXXXXXXX)
printf 'Pod %s, remote report directory %s\n' "$POD" "$ROW_DIR"
```

The CLI uses the relay container's database, signer and storage configuration. Keep this shell open. For recovery from another shell, save the context, namespace, release, pod name, `ROW_DIR` and local `OUT` in the restricted case record.

## 1. Submit once and preview the original

```bash
ud submit --pubkey "$USER_PUBKEY" --requested-by "$REQUESTED_BY" > "$OUT/original.json"
DELETE_ID=$(jq -er .id "$OUT/original.json")
preview_rc=0
ud run "$DELETE_ID" --read-only --write-row-ids "$ROW_DIR/preview.ndjson" \
    > "$OUT/preview-run.json" 2> "$OUT/preview.stderr" || preview_rc=$?
```

Repeating an identical submission returns the saved original. A different requester or reason for that target yields a conflict with the existing ID. Inspect that ID before proceeding. For another preview of the saved inventory, run from the original with a fresh report path.

**Find the preview ID while it runs.** In a second shell with access to the same file, read its first line with `head -n 1 "$ROW_DIR/preview.ndjson" | jq -er .request_id`. For a pod, restore the recorded context, namespace and pod variables and use `kubectl --context "$CTX" -n "$NS" exec "$POD" -c relay -- head -n 1 "$ROW_DIR/preview.ndjson" | jq -er .request_id`. The worker writes the header before its first stage.

**Retrieve a pod report.** Standard output and stderr are already in local `OUT`. The row file lives in the pod. After the worker stops, copy it from the same pod, then compare checksums before using it as evidence. The example uses `sha256sum` in the pod and `shasum` locally (or use local `sha256sum`). A configured shell with `ROW_DIR=$OUT` already has the report.

```bash
relay cat "$ROW_DIR/preview.ndjson" > "$OUT/preview.ndjson.partial"
remote_sha=$(relay sha256sum "$ROW_DIR/preview.ndjson" | awk '{print $1}')
local_sha=$(shasum -a 256 "$OUT/preview.ndjson.partial" | awk '{print $1}')
test "$remote_sha" = "$local_sha"
mv "$OUT/preview.ndjson.partial" "$OUT/preview.ndjson"
```

If the report never opened, skip the transfer and check `preview.stderr` for the preview ID. If the pod disappeared, record which evidence was lost. PostgreSQL retains the stage history. A fresh preview from the original produces a separate report of current selections.

## 2. Inspect the preview

On completion or exit 3, the result JSON contains the preview ID in `.id`. If the command failed before returning JSON, set `PREVIEW` to the UUID from the error in `$OUT/preview.stderr` and start with the `ud inspect` line below. An error before preview creation has no new ID.

```bash
PREVIEW=$(jq -er .id "$OUT/preview-run.json")
ud inspect "$PREVIEW" > "$OUT/preview.json"
jq '{target, status, inventory_manifest, stages: [.stage_history[] |
    {stage, target_community_id, status, last_error, result: .metadata_json.result}]}' "$OUT/preview.json"
echo "Preview exit code: $preview_rc"
```

On exit 3, inspect the current stage. If the invocation reached its 100-handler limit, resume the preview and inspect again. If a community is already quiescing or fenced, wait for its deletion to progress before resuming. For a failure, inspect `execution.last_error` and the stage error, fix the cause and observe `next_attempt_at` before retrying. To resume, run `ud run "$PREVIEW" --read-only --write-row-ids "$ROW_DIR/preview.ndjson"` and inspect `"$PREVIEW"` again. Preserve a file ending in a partial line and use a new path for subsequent attempts. After a pod retry, retrieve the updated report and keep the earlier copy with its attempt.

## 3. Verify the preview for this user

```bash
jq -e '.status == "completed" and all(.stage_history[]; .status == "completed")' "$OUT/preview.json"
counts() { jq -r 'select(.record != "attempt") |
    [.stage, (.community // "global"), .action] | @tsv' "$@" | LC_ALL=C sort | uniq -c; }
test "$(head -n 1 "$OUT/preview.ndjson" | jq -er .request_id)" = "$PREVIEW"
jq -e --slurpfile original "$OUT/original.json" '
    .inventory_digest == $original[0].inventory_digest and
    .inventory_manifest == $original[0].inventory_manifest' "$OUT/preview.json"
counts "$OUT/preview.ndjson"
```

Check that the original request targets the user and that the preview lists the communities you expect. Review each community's label, relationship and owner counts. If only the user or their direct agents own Garden, expect `would_submit` and zero child requests from the preview. If another owner shares Studio, expect participation cleanup there. Check a sample of selected event keys and storage versions against the source and confirm they still exist. Review any unexpected selection, omission, or shared-file decision before continuing. See the [SQL and storage verification commands](operator-user-deletion-preview.md).

For a live preview, record the environment, original and preview IDs, inventory digest, verified findings and restricted evidence location in the case. Keep raw row keys in restricted storage. Manual command output is in the captured files. Use `inspect` for durable progress and errors. A community drain job has its own pod logs and request history. Remove temporary pod copies after verifying the transfer and follow your deployment’s evidence retention policy. Stop here for live data.

## 4. Approve the deletion and run it with a separate row file

**Requesting operator — stop after preview verification and hand off to a different person.** Give the approver the environment, target, original request ID, preview ID, reviewed inventory digest, and your verification findings through a private channel. Print the IDs and digest from the verified preview.

```bash
jq --arg original "$DELETE_ID" '{target, original_id: $original, preview_id: .id, inventory_digest}' "$OUT/preview.json"
```

Wait for the other person to record their decision. The CLI takes the approver name from a command-line argument. The operators are responsible for making this a two-person review.

**Independent approver — review in your own shell.** Connect to the same environment and define the appropriate `ud` function from the setup above. If the environment changes, repeat steps 1–3 there first. Set `DELETE_ID`, `PREVIEW` and `DIGEST` from the handoff. Set `APPROVED_BY` to your own operator identity. Inspect both requests and review the findings. Confirm the target, completed preview and matching inventory digests before deciding.

```bash
ud inspect "$PREVIEW" | jq '{id, target, status, inventory_digest, stage_history}'
ud inspect "$DELETE_ID" | jq '{id, target, requested_by, status, inventory_digest}'
```

If you approve, record your decision against the **original** ID and the digest you reviewed, then notify the requester.

```bash
ud approve "$DELETE_ID" --approved-by "$APPROVED_BY" --inventory-digest "$DIGEST"
```

**Requesting operator — resume after approval.** In your original shell, inspect the recorded approver and digest. Confirm the named person is the person who reviewed the request. Before the first deletion run, check for a matching approval recorded under a different operator identity.

```bash
ud inspect "$DELETE_ID" > "$OUT/delete-before.json"
jq '.approvals[] | {approved_by, approved_at, inventory_digest}' "$OUT/delete-before.json"
DIGEST=$(jq -er .inventory_digest "$OUT/preview.json")
jq -e --arg digest "$DIGEST" '.status == "approved" and .inventory_digest == $digest and
    (.requested_by as $requester | any(.approvals[]; .inventory_digest == $digest and .approved_by != $requester))' "$OUT/delete-before.json"
```

Once you have confirmed the independent approval, run deletion. To resume an approved deletion already in progress, repeat this run command with its existing report.

```bash
delete_rc=0
ud run "$DELETE_ID" --delete --write-row-ids "$ROW_DIR/delete.ndjson" > "$OUT/delete-run.json" || delete_rc=$?
```

## 5. Inspect deletion, including pending communities

```bash
ud inspect "$DELETE_ID" > "$OUT/delete.json"
jq '{status, execution, stages: [.stage_history[] | {stage, target_community_id,
    status, last_error, result: .metadata_json.result, waiting: .metadata_json.waiting}]}' "$OUT/delete.json"
echo "Deletion exit code: $delete_rc"
```

Inspect even on a nonzero exit. A pending owned community can leave the user request `running` with exit 3. Under the `global_cleanup` stage, `metadata_json.waiting.summary.remaining` gives each outstanding observation, its reason and next operator action. Use the child request ID when one is present. Use the [community deletion runbook](operator-community-deletion.md) to configure the community worker (including `REDIS_URL`), have a different person review and approve an operator-origin child, then run it. Once the community reaches `tombstone`, repeat the **run and inspect** commands for the same `DELETE_ID` and report path. For a stage limit or failure, use the recovery steps in step 2.

## 6. Verify what finished and tell the user what remains

For a disposable Kubernetes deployment, retrieve `delete.ndjson` using the step 1 copy and checksum procedure with the deletion filename.

```bash
counts "$OUT/delete.ndjson"
jq '.stage_history[] | select(.stage == "global_cleanup") |
    (.metadata_json.waiting.summary // .metadata_json.result.summary)' "$OUT/delete.json"
```

Compare the selected records with the preview. Row files record selections before a batch commits, and retries can repeat entries. Use the saved handler results and direct checks for the outcome. For example, repeat the [event lookup](operator-user-deletion-preview.md) for an event selected for removal in Studio. Expect zero matching rows after successful deletion. Verify that an expected retained record or shared storage version still exists. Check pending community requests before reporting deletion of an entire community.

Give the user a plain-language summary of verified removals, retained records and why, skipped work, and anything pending with its next action. A completed request can still list `gate_user` and `global_cleanup` under `skipped_unimplemented`. Global operator roles, listener registrations and feedback can remain. Check the [retention rules](operator-user-account-retention.md) and any separate community retention obligations.

For example, after verifying a partial run: “We removed your membership and the selected messages from Studio. Studio and its shared file remain because other people use them. Garden is waiting for separate community-deletion approval. Global account cleanup is still outstanding.”
