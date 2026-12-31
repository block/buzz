# Preview, verify and run a user deletion

Keep the relay online throughout. Configure the identity adapter base URL when using an external provider.

**Staging development tests.** A developer may test deletion of a staging test account without a second operator's approval. Verify the target and review the preview in steps 1–3. The current worker requires an approval record in every environment, so a staging run with zero recorded approvals needs a worker change. Production deletions require [independent approval](#4-approve-the-deletion-and-run-it-with-a-separate-row-file).

**Phase 2 warning.** Even after the provider blocks login and revokes access, relays without write enforcement can still accept writes and uploads from the user and their agents during cleanup. After deletion, an old key can reconnect wherever relay admission rules allow it. Relay-side write and upload blocking is planned for Phase 3.

## What changed in submit and run

Each submission creates a new request ID and discovers the user’s current communities. Submit once for each inventory you intend to review. Save the original ID as `DELETE_ID`. Each read-only run from that ID creates a preview with its own ID, stage history and row report. The preview uses the original's saved community inventory and digest.

| Operator action | Which ID to use | What you can inspect afterward |
| --- | --- | --- |
| Submit the user | Save `.id` from `submit` as `DELETE_ID` | The new original is `inventoried`. It holds the target, requester, inventory and digest. Its stage history is empty. |
| Preview the full workflow | Pass `DELETE_ID` to `run --read-only`. Save the returned `.id` as `PREVIEW`. | `inspect PREVIEW` shows that preview's stages, results and errors. The preview needs no approval and leaves the user's data in place. |
| Resume a stopped preview | Pass **that preview's ID** to `run --read-only` | The worker continues from its saved progress. Existing read-only IDs from the earlier submission flow also work here. |
| Start a second preview | Pass **the original ID** to `run --read-only` with a fresh report path | The second preview gets another UUID and independent history. You can still inspect the first one. |
| Run the current worker with approval | A second person approves `DELETE_ID` and its digest. The requester runs `DELETE_ID` with `--delete`. | `inspect DELETE_ID` shows the approval and actual deletion stages. A retry uses this same original ID. |

For example, suppose Alice belongs to Studio and owns Garden. Submission saves those communities and her relationship to each. If the preview selects ten Studio messages, its row file identifies those messages and its stage history records the handler result. Inspecting the original immediately afterward still shows zero deletion stages. The digest covers the saved inventory. Each run selects matching rows from the data present when its handlers run, so later writes can change which messages appear in the next report.

The old `submit --read-only` option remains available for existing scripts and is hidden from help. It performs its own discovery. Existing read-only requests can run without approval. For new work use the original ID so each preview uses the same inventory.

## Choose where to run the CLI

Start a fresh interactive Bash shell and use local `jq`. Set `USER_PUBKEY` to the verified hex key or npub and `REQUESTED_BY` to your operator identity. Create a private directory on your workstation for this run. Set `CASE_DIR` to your restricted evidence location for reports containing user data. For test fixtures, you can use the default temporary directory.

```bash
set -o pipefail
umask 077
OUT=$(mktemp -d "${CASE_DIR:-${TMPDIR:-/tmp}}/user-deletion.XXXXXXXX")
test -n "$OUT" && printf 'Operator reports in %s\n' "$OUT"
```

If directory creation fails, fix the path or permissions and repeat setup before continuing. Run each numbered step after the previous one succeeds.

**Configured shell.** Load the intended `DATABASE_URL`, `BUZZ_S3_ENDPOINT`, `BUZZ_S3_BUCKET`, region, storage credentials and trusted relay signer. The preview writes workflow history and reads source data. Use the same signer during verification and deletion.

```bash
ud() { buzz-admin user-deletions "$@"; }
ROW_DIR=$OUT
```

**Kubernetes relay pod.** Open the access guide for the deployment named in the case. Use it to authenticate and identify the Kubernetes context, namespace and Helm release. To see the contexts available after login, run `kubectl config get-contexts`. Set `CTX`, `NS` and `RELEASE` from the deployment record. See [Kubernetes contexts](https://kubernetes.io/docs/tasks/access-application-cluster/configure-access-multiple-clusters/), [running a command in a container](https://kubernetes.io/docs/reference/kubectl/generated/kubectl_exec/) and the [Buzz chart’s deployment inputs](../deploy/charts/buzz/README.md#required-inputs).

For step 3, identify where the deployment permits read-only SQL queries against the relay database, which storage role can list versions in the relay’s bucket, and where the requester can open the restricted evidence. Get the bucket, region and endpoint from the deployment record. If an input is missing, ask the deployment owner for the corresponding access guide and record its link in the restricted case.

Confirm that the deployed CLI supports previews from the original ID and that its database migrations are current. In your workstation shell, list the relay pods and select a Ready pod.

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

Check that `ud run --help` includes “Original request UUID, or the preview UUID to resume a read-only run.” If it is missing, select a pod with the updated relay image. Confirm `ROW_DIR` names a private directory before starting.

This command shares the serving relay container's memory limit. Pod replacement interrupts it and can remove its local files. PostgreSQL keeps the request and stage history. The community drain uses a separate [Kubernetes Job](operator-community-deletion.md). Keep the relay online. Keep this shell open. For recovery from another shell, save the context, namespace, release, pod name, `ROW_DIR` and local `OUT` in the restricted case record.

## 1. Submit once and preview the original

**Accounts with more than one key.** A request covers one key, but blocking and deletion at the identity provider affect the entire account. Before submitting anything, list the current key and all historical keys from the identity provider, and confirm that the deployed provider supports multi-key deletion. Select the key your identity provider accepts for account deletion, per its operator guide. Every other key gets a Buzz-only request with `--skip-account`, which cleans the key’s Buzz data without calling the provider.

Give each key its own shell, report directory and independent approval, and work in this order:

1. **Block the login with the selected key.** Follow the steps below without `--skip-account`. Stop when `delete_account` reports `awaiting_verified_buzz_cleanup`, and keep that shell open.
2. **Clean up the other keys one at a time.** For each one, run `start_preview --skip-account` and confirm `inventory_manifest.skip_account` is true on the original request. Finish and verify that deletion before submitting the next key. Each request saves community ownership at submission. If two keys that co-own a community are submitted together, each expects the other to remain an owner, and the second stops with `community owner handoff required`.
3. **Delete the account.** Once every other key is verified, return to the selected key’s shell and run `run_approved_deletion --cleanup-verified`.

If a provider returns 409, stop and escalate to the identity provider’s operator. The login may already be blocked while local sessions remain active, and a conflict does not establish that the account is absent. A deletion that has started stays active, so a replacement for the same key is refused with `another deletion is in progress for this user`, even once approved. No CLI command closes the original. Submit a replacement, with fresh approval, only if the original deletion never ran.

You can submit a request even when you expect zero matching rows. A verified preview with zero proposed row changes can proceed through the same independent approval and deletion steps. The original request’s `--skip-account` setting still determines whether the workflow calls the external provider when one is configured.

```bash
start_preview() {
    [[ -d "$OUT" && -n "$ROW_DIR" ]] || { echo "Repeat report directory setup."; return 1; }
    ud submit --pubkey "$USER_PUBKEY" --requested-by "$REQUESTED_BY" "$@" > "$OUT/original.json" || return 1
    DELETE_ID=$(jq -ers 'first.id | strings | select(length > 0)' "$OUT/original.json") || return 1
    printf 'Original request %s\n' "$DELETE_ID"
    preview_rc=0
    ud run "$DELETE_ID" --read-only --write-row-ids "$ROW_DIR/preview.ndjson" \
        > "$OUT/preview-run.json" 2> "$OUT/preview.stderr" || preview_rc=$?
    printf 'Preview exit code %s. See %s/preview.stderr for errors.\n' "$preview_rc" "$OUT"
}
start_preview || echo "Submission failed. Inspect the error before continuing."
```

To capture a fresh inventory, submit again and save the new ID. Each request needs its own approval. Only one deletion can execute for the same key at a time, including while it waits to retry. Resume interrupted work with its saved ID. For another preview of the saved inventory, run from the original with a fresh report path.

**Find the preview ID while it runs.** In a second shell with access to the same file, read its first line with `head -n 1 "$ROW_DIR/preview.ndjson" | jq -er .request_id`. For a pod, restore the recorded context, namespace and pod variables and use `kubectl --context "$CTX" -n "$NS" exec "$POD" -c relay -- head -n 1 "$ROW_DIR/preview.ndjson" | jq -er .request_id`. The worker writes the header before its first stage.

**Retrieve a pod report.** Standard output and stderr are already in local `OUT`. The row file lives in the pod. After the worker stops, copy it from the same pod, then compare checksums before using it as evidence. The example uses `sha256sum` in the pod and `shasum` locally (or use local `sha256sum`). A configured shell with `ROW_DIR=$OUT` already has the report.

```bash
copy_report() {
    local file=$1 remote_sha local_sha
    relay cat "$ROW_DIR/$file" > "$OUT/$file.partial" || return 1
    remote_sha=$(relay sha256sum "$ROW_DIR/$file" | awk '{print $1}') || return 1
    local_sha=$(shasum -a 256 "$OUT/$file.partial" | awk '{print $1}') || return 1
    [[ -n "$remote_sha" && "$remote_sha" == "$local_sha" ]] || return 1
    mv "$OUT/$file.partial" "$OUT/$file"
}
copy_report preview.ndjson || echo "Transfer failed. Keep the partial file and retry before verification."
```

If the report never opened, skip the transfer and check `preview.stderr` for the preview ID. If the pod disappeared, record which evidence was lost. PostgreSQL retains the stage history. A fresh preview from the original produces a separate report of current selections.

## 2. Inspect the preview

On completion or exit 3, read the preview ID from the result. If the result is empty, the error may carry the ID instead. If neither file identifies a preview, read the error before starting another run.

```bash
PREVIEW=$(jq -ers 'first.id | strings | select(length > 0)' "$OUT/preview-run.json") ||
    PREVIEW=$(sed -nE 's/^.*preview request ([0-9a-f-]{36}):.*$/\1/p' "$OUT/preview.stderr" | head -n 1)
if [[ -n "$PREVIEW" ]] && ud inspect "$PREVIEW" > "$OUT/preview.json"; then
    jq '{target, status, inventory_manifest, stages: [.stage_history[] |
    {stage, target_community_id, status, last_error, waiting: .metadata_json.waiting, result: .metadata_json.result}]}' "$OUT/preview.json"
else
    echo "Could not inspect the preview. Read $OUT/preview.stderr and recover the preview ID."
fi
```

On exit 3, inspect the current stage. At `wait_for_draining`, wait for the blocking upload ticket to clear before resuming the same preview. If the invocation reached its 100-handler limit, resume the preview and inspect again. If a community is already quiescing or fenced, wait for its deletion to progress before resuming. For a failure, inspect `execution.last_error` and the stage error, fix the cause and observe `next_attempt_at` before retrying. If the report never opened, fix the path and resume the same preview. If it contains complete lines from this preview, resume using the same file so the worker can append to it. Run `ud run "$PREVIEW" --read-only --write-row-ids "$ROW_DIR/preview.ndjson"`, then refresh the saved inspection with `ud inspect "$PREVIEW" > "$OUT/preview.json"`. For a pod, copy and verify the updated report again.

If you lost the earlier report after a stage ran, or it ends in a partial line, preserve the available evidence. Start a fresh preview from the original in fresh report directories before seeking approval. A resumed preview visits only the remaining work and cannot reconstruct the earlier rows.

If the preview pauses, show the requester the saved inspection and any row report available so far through the restricted case record. Identify the stage that paused and label the report incomplete. After resuming, share the refreshed files.

## 3. Verify the preview for this user

```bash
counts() { jq -r 'select(.record != "attempt") |
    [.stage, (.community // "global"), .action] | @tsv' "$@" | LC_ALL=C sort | uniq -c; }
verify_preview() {
    local report_id
    report_id=$(head -n 1 "$OUT/preview.ndjson" | jq -ers 'first | select(.mode == "read-only") | .request_id | strings') || return 1
    [[ -n "$PREVIEW" && "$report_id" == "$PREVIEW" && ! -e "$OUT/preview.ndjson.partial" ]] || return 1
    jq -es --arg preview "$PREVIEW" --arg id "$DELETE_ID" --slurpfile original "$OUT/original.json" '
        first as $p | $original[0] as $o |
        $o.id == $id and $p.id == $preview and
        $p.target == ("read-only:" + $id + "/" + $preview + "/" + $o.target) and
        $p.status == "completed" and ($p.stage_history | length > 0) and
        all($p.stage_history[]; .status == "completed") and
        ($o.inventory_digest | type == "string") and $p.inventory_digest == $o.inventory_digest and
        $p.inventory_manifest == $o.inventory_manifest' "$OUT/preview.json" &&
        counts "$OUT/preview.ndjson"
}
verify_preview || echo "Preview verification failed. Stop here and inspect the IDs, stages and report."
```

Check that the original request targets the user and that the preview lists the communities you expect. Review each community's label, relationship and owner counts. If only the user or their direct agents own Garden, expect `would_submit` and zero child requests from the preview. If another owner shares Studio, expect participation cleanup there. Use the [source checks for messages and shared files](operator-user-deletion-preview.md#check-ownership-and-expected-survivors) to compare the preview with examples chosen independently of the report.

**Show the requester what you verified.** Before closing a preview or seeking deletion approval, show the person who requested the operation the full output of `ud inspect "$PREVIEW"` saved in `$OUT/preview.json` and the contents of `$OUT/preview.ndjson`. For large reports, provide links the requester can open in the restricted case record. Limit raw evidence to authorized recipients.

For each example, state what you expected, what you found in the source, and what the preview proposed. Identify any checks you could not complete. Ask the requester whether anything is missing or unexpectedly included. Resolve discrepancies before seeking independent approval.

The preview copies the original requester. Record who actually ran each preview and who received its report in the restricted case record, using your deployment’s authenticated access logs where available.

Record the environment, original and preview IDs, inventory digest, verified findings and restricted evidence location in the case. Keep raw row keys in restricted storage. Manual command output is in the captured files. Use `inspect` for durable progress and errors. A community drain job has its own pod logs and request history. Remove temporary pod copies after verifying the transfer and follow your deployment’s evidence retention policy.

## 4. Approve the deletion and run it with a separate row file

**Requesting operator — stop after preview verification and hand off to a different person.** Give the approver the environment, target, original request ID, preview ID, reviewed inventory digest, and your verification findings through a private channel. Print the IDs and digest from the verified preview.

```bash
verify_preview && jq --arg original "$DELETE_ID" '{target, original_id: $original, preview_id: .id, inventory_digest}' "$OUT/preview.json"
```

Wait for the other person to record their decision. The CLI takes the approver name from a command-line argument. The operators are responsible for making this a two-person review.

**Independent approver — review in your own shell.** Connect to the same environment and define the appropriate `ud` function from the setup above. If the environment changes, repeat steps 1–3 there first. Set `DELETE_ID`, `PREVIEW` and `DIGEST` from the handoff. Set `APPROVED_BY` to your own operator identity. Inspect both requests and review the findings. Confirm the target, completed preview and matching inventory digests before deciding.

```bash
ud inspect "$PREVIEW" | jq '{id, target, status, inventory_digest, skip_account: (.inventory_manifest.skip_account // false), stage_history}'
ud inspect "$DELETE_ID" | jq '{id, target, requested_by, status, inventory_digest, skip_account: (.inventory_manifest.skip_account // false)}'
```

If you approve, record your decision against the **original** ID and the digest you reviewed, then notify the requester.

```bash
ud approve "$DELETE_ID" --approved-by "$APPROVED_BY" --inventory-digest "$DIGEST"
```

**Requesting operator — resume after approval.** In your original shell, inspect the recorded approver and digest. Confirm the named person is the person who reviewed the request. Before the first deletion run, check for a matching approval recorded under a different operator identity. During a relay rollout or rollback, run the deletion only with the serving relay's signing key. Use a relay pod, or set the configured shell's signer to that key. Older relays do not take the community-wide roster lock, so a removal signed with a different key can race their roster writes.

```bash
DELETE_REPORT=delete.ndjson
read -rp 'Identity of the person who confirmed approval: ' EXPECTED_APPROVER
run_approved_deletion() {
    local digest
    verify_preview > /dev/null || { echo "Preview verification failed."; return 1; }
    digest=$(jq -ers 'first.inventory_digest | strings' "$OUT/preview.json") || return 1
    ud inspect "$DELETE_ID" > "$OUT/delete-before.json" || return 1
    jq -es --arg id "$DELETE_ID" --arg digest "$digest" --arg who "$EXPECTED_APPROVER" '
        first | .id == $id and .inventory_digest == $digest and
        (.status | IN("approved", "running", "retry_wait", "completed")) and
        ($who != "" and $who != .requested_by) and
        any(.approvals[]; .approved_by == $who and .inventory_digest == $digest)
    ' "$OUT/delete-before.json" || { echo "Independent approval check failed. Stop here."; return 1; }
    delete_rc=0
    ud run "$DELETE_ID" --delete "$@" --write-row-ids "$ROW_DIR/$DELETE_REPORT" > "$OUT/delete-run.json" || delete_rc=$?
    printf 'Deletion exit code %s. Inspect this request in step 5.\n' "$delete_rc"
}
run_approved_deletion
```

## 5. Inspect deletion, including pending communities

```bash
ud inspect "$DELETE_ID" > "$OUT/delete.json"
jq '{status, execution, stages: [.stage_history[] | {stage, target_community_id,
    status, last_error, result: .metadata_json.result, waiting: .metadata_json.waiting}]}' "$OUT/delete.json"
echo "Deletion exit code: $delete_rc"
```

To clean up Buzz data while keeping the external login, add `--skip-account` to `user-deletions submit` before approval. The saved inventory records this choice. Both external stages then record a successful skip, including on resume. The final account stage advances without waiting for `--cleanup-verified`. The login can remain active during cleanup. Buzz still checks the media drain and completes its local cleanup and final review.

Without that option, a matching provider `404 account_not_found` at either stage records the external account as absent. If the account was absent at the block step, the final step requires cleanup verification and skips the delete call. Other errors require inspection.

When `delete_account` reports `awaiting_verified_buzz_cleanup`, check the saved Buzz cleanup results for this request. Once verified, run `run_approved_deletion --cleanup-verified` and inspect again. The configured provider confirms deletion of the login and account in one response. With no provider configured, the same `--cleanup-verified` step records a skip and continues local deletion.

If the final provider call times out or returns an unconfirmed response, inspect the stage error and wait until `next_attempt_at`. Before retrying, verify that the provider can only delete the originally approved account for this key. If the key now belongs to a replacement account, stop. Rerun `run_approved_deletion --cleanup-verified` on the same request. This also resumes requests with the older `inspect_account_deletion_outcome` marker. A matching deletion receipt confirms deletion. A matching `404 account_not_found` records only that the adapter account is absent.

Inspect even on a nonzero exit. A pending owned community can leave the user request `running` with exit 3. Under the `wait_for_completion` stage, `metadata_json.waiting.summary.remaining` gives each outstanding observation, its reason and next operator action. Use the child request ID when one is present. Use the [community deletion runbook](operator-community-deletion.md) to configure the community worker (including `REDIS_URL`), have a different person review and approve an operator-origin child, then run it. Once the community reaches `tombstone`, repeat `run_approved_deletion` and the **inspect** command for the same `DELETE_ID` and report path. For a stage limit or failure, inspect the current stage and retry time as in step 2. Keep the same deletion request and report when resuming. If its row file is incomplete or lost, keep any evidence you have, set `DELETE_REPORT` to a fresh filename and record the gap in the case. The new file covers subsequent work only.

## 6. Verify what finished and tell the user what remains

If you ran the CLI in a Kubernetes pod, retrieve the deletion report with `copy_report "$DELETE_REPORT"`. Continue after the checksum matches.

```bash
counts "$OUT/$DELETE_REPORT"
jq '.stage_history[] | select(.stage == "wait_for_completion" or .stage == "global_cleanup") |
    (.metadata_json.waiting.summary // .metadata_json.result.summary)' "$OUT/delete.json"
```

Compare the selected records with the preview. Row files record selections before a batch commits, and retries can repeat entries. Use the saved handler results and direct checks for the outcome. For example, repeat the [event lookup](operator-user-deletion-preview.md) for an event selected for removal in Studio. Expect zero matching rows after successful deletion. Verify that an expected retained record or shared storage version still exists. Check pending community requests before reporting deletion of an entire community.

**For multi-key account deletion**, verify cleanup for every listed key. In the selected key’s report directory, check for a provider deletion receipt matching the original request and key.

```bash
jq -e '. as $request | any(.stage_history[];
    .stage == "delete_account" and .status == "completed" and
    (.metadata_json.result.deletion_receipt |
        .request_id == $request.id and .pubkey == $request.target and .account_deleted == true))' "$OUT/delete.json"
```

If this check fails, inspect the provider outcome before reporting the account deleted. A skipped stage or an absent-account response does not confirm that this request deleted the account.

Share the final inspection (`$OUT/delete.json`) and saved row report (`$OUT/$DELETE_REPORT`) with the authorized requester through the restricted case record. Include the results of the source checks and identify any gaps across attempts.

Give the user a plain-language summary of verified removals, retained records and why, skipped work, and anything pending with its next action. A legacy request can still list `gate_user` and `global_cleanup` under `skipped_unimplemented`. Requests saved before workflow version 4 have no `purge_global` stage, so database operator roles, listener registrations and feedback with no community can remain; run the [global command](operator-user-account-cleanup.md#explicit-smaller-scopes) for them. Check the [retention rules](operator-user-account-retention.md) and any separate community retention obligations.

For example, after verifying a partial run: “We removed your membership and the selected messages from Studio. Studio and its shared file remain because other people use them. Garden is waiting for separate community-deletion approval. Global account cleanup is still outstanding.”
