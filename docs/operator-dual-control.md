# Operator dual control

A relay can require two operators for its most consequential operator actions. The setting is the **signer mode**: 1 (the default) or 2 total signers, proposer included. It is stored in the database (`operator_signer_mode`; no row means 1), so the relay, the deletion drain and manual workers all read one value.

## What needs two operators

In mode 2 these actions run only through an approved operator command:

- relay roster changes, including granting or revoking the service operator role;
- NIP-FI policy, the NIP-FI Nostr issuer allowlist switch (`propose nip-fi-allowlist enable|disable`) and members-only policy changes;
- community ownership transfer, including legacy provisioning that would replace an existing owner (legacy provisioning that only sets the first owner of a new community stays a single-operator action);
- community and user deletion approval;
- starting a backfill;
- an operator channel rename that needs operator authority (an archived channel, or one the operator doesn't administer);
- making a person a channel owner (`POST /api/admin/v1/channel-owners`);
- changing the signer mode.

Community owners and admins still edit allowlist keys themselves (kind `9037` and `/api/nip-fi/allowlist`); only the operator's switch needs two. Everything else (moderation, throttles, backfill pause/resume/retry/validate, create-only provisioning, archive, deletion intake, invites, member changes) stays a single-operator action. A direct call to a two-operator route in mode 2 answers `409` with code `dual_control_required`: flat on the operator origin (`{"error":"<message>","code":"dual_control_required"}`) and nested on the admin host (`{"error":{"code":"dual_control_required","message":"<message>","requestId":"…"}}`). In mode 1 every route behaves as before.

## Commands

The command API is mounted on the admin host at `/api/admin/v1/commands` and on the operator origin at `/operator/commands`, with each host's usual NIP-98 authentication. Only explicit operators (configured keys or `operator` roster rows, without the owner fallback) can propose, approve or cancel.

Each command also carries a top-level `target` naming what a deletion approval would delete. A pending `community_deletion_approve` has `{"community_id": "<uuid>", "community_host": "<host>"}`, and a pending `user_deletion_approve` has `{"pubkey": "<64 hex>"}`. Each is filled only while its request is still `inventoried`, not blocked, and has exactly the command's digest. A user deletion must also be the original request, not a read-only preview. In every other case `target` is `null`: other kinds, executed or cancelled commands, a missing or changed request, and a failed lookup. Nothing about the target is stored on the command.

```sh
buzz operator --origin https://ops.example propose operator-upsert --pubkey <hex> --role operator
buzz operator --origin https://ops.example list
buzz operator --origin https://ops.example approve <command-id>   # a different operator
buzz operator --origin https://ops.example cancel <command-id>
```

- Completing the quorum executes the command in the same request: the proposal in mode 1, the approval in mode 2. The action and the command's receipt commit in one transaction.
- Retrying with the same command ID returns the committed receipt. Reusing an ID with a different intent is refused.
- An effect after commit (policy cache invalidation, the members-only sweep, closing a disabled allowlist issuer's sessions, channel discovery publication) is recorded with the receipt as `effects_pending` and cleared once it completes. A retry runs only an effect still outstanding, against current state: a members-only sweep whose community has since reopened is skipped. A failed publication stays outstanding until a retry succeeds. A retried allowlist disable closes the retired issuer's sessions on this pod again but doesn't re-trace the switch; telling peers is best effort, and a peer that misses it catches up on its next rescan.
- A `nip_fi_policy` command answers its saved `receipt` (the policy as accepted) and a `live` readback of the operation's current state.
- Executed is not successful. A `backfill_start` whose capture fails or times out executes with `receipt.outcome: "failed"` and the diagnostic in `receipt.detail`, counting the attempt as a direct start does; `buzz operator propose`/`approve` exit nonzero for it.
- Commands don't expire. Approval re-checks every signer's eligibility and the command's saved preconditions, and fails if they no longer hold. Any eligible operator can cancel a pending command.
- For a channel rename, the operator who completes the quorum supplies the signed kind:9002; `buzz operator` builds it.
- A channel owner grant (`propose channel-owner-grant --community-host <host> --channel-id <uuid> --channel-name <name> --pubkey <hex> [--reason <text>]`) needs both the channel's ID and its current name, so the approver sees which channel it is. Execution refuses it with `409 channel_name_mismatch` if the channel no longer has that name, and runs every check of the direct route again. The proposer is recorded as the acting operator; neither signer can be the receiver. The grant, its audit records and its channel notice commit with the receipt, and the command ID is the grant's request ID.

## Changing the signer mode

`buzz operator propose signer-mode --signers 2` raises the mode with the current single signer; lowering it from 2 needs two. A change runs only from a quiet state:

- no other pending command;
- no unresolved community deletion request;
- no approved user deletion still running;
- no outstanding delayed search-index cleanup.

Read-only previews and user-deletion inventories nobody approved don't block. The relay also refuses any change that would leave fewer distinct eligible operator keys than the mode. A configured key and its roster copy count once, and service operators don't count.

To activate: pause affected automation, reach the quiet state, confirm every relay and deletion worker runs this release and at least two human operator keys exist, switch to 2, grant service roles under two signers, then resume.

## Service operators

A service operator is a machine identity with one fixed role: reads, create-only provisioning, archive and unarchive, deletion intake and invites, plus ownership transfer guarded by `expected_owner_pubkey`, which it may run directly in mode 2. It has no roster authority, can't propose or approve commands and earns no quorum credit. A key can't be both a service operator and an ordinary operator. Service operators don't appear in the `/operators` roster.

## Deletions in mode 2

The drain still accepts intake but stops each owner request at `inventoried`, without automatic approval. Approve with `buzz operator propose community-deletion-approve` or `user-deletion-approve`, naming the inventory digest. Destructive claims require an approval linked to an executed command; a half-run deletion resumes against its recorded approval. `buzz-admin deletions approve --approved-by` is free text and is never treated as signed evidence in mode 2.
