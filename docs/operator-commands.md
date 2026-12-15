# Approve an operator command

Use this workflow to rename a listed stream or forum with independent approval
from a second relay operator. Both operators use their own Nostr credentials
and connect to the deployment's admin API origin. The admin API must use
`BUZZ_ADMIN_AUTH=nip98`.

1. The proposer chooses a request UUID and records the exact community,
   channel ID, current name and new name.

   ```sh
   buzz --relay https://admin.example.org admin-commands --community chat.example.org \
     propose-rename --id 019590d4-a6d7-7e16-8ab6-25857e8ae077 \
     --channel 327083dd-ed10-4afa-9c7e-c92f860fafb6 --from old-name --name new-name
   ```

2. The second operator checks the proposal, including the two names.

   ```sh
   buzz --relay https://admin.example.org admin-commands --community chat.example.org \
     show --id 019590d4-a6d7-7e16-8ab6-25857e8ae077
   ```

3. The second operator approves the exact change. The relay commits the
   approval before the CLI submits the signed rename.

   ```sh
   buzz --relay https://admin.example.org admin-commands --community chat.example.org \
     approve-rename --id 019590d4-a6d7-7e16-8ab6-25857e8ae077 \
     --channel 327083dd-ed10-4afa-9c7e-c92f860fafb6 --from old-name --name new-name
   ```

If execution is interrupted after approval, the same approver can retry
`approve-rename` or run `run-rename --id <request ID>` with the same admin origin
and community. The rename and the receipt commit together. A retry returns the
original receipt, including its event ID. If the channel is private, unlisted
or renamed in the meantime, execution is refused. Submit a fresh proposal
to approve a different change.

This workflow accepts typed rename arguments. Ordinary channel edits keep
their existing authorization and entry points.

Apply the operator command table migration before enabling the workflow.
Upgrade the community deletion executors to a version that purges the table
before routing proposals to the new relay.
