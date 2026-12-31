# Account cleanup: retained records and boundaries

Account cleanup removes attributable credentials, access and personal account
records. It does not mean every reference to an identity disappears. Where
ownership or treatment is uncertain, preserve the record and report the gap.
Do not infer permission to delete another person's data from a matching key.

| Records | Treatment |
| --- | --- |
| Shared channel creator attribution | Keep `channels.created_by`. Channel content belongs to content cleanup; account cleanup removes the target's membership. |
| Repositories, Git history and routing | Keep repositories, history, name mappings and required owner references. Do not automatically transfer repositories or make them read-only for other users. Retaining a routing reference is not proof that the target's access has been revoked. |
| Other people's role provenance | Keep non-null `relay_operators.added_by` on surviving roles. Removing the target's own role is separate. |
| Moderation and enforcement | Keep bans, reports, moderation actions, admin action history and rate-limit history, including identifying keys and notes. Pending actions and copied payloads still require review before claiming complete access revocation or erasure. |
| Audit history | Keep operator audit and hash-chained audit history intact. Record new role revocations in the normal audit trail. |
| Shared device registrations | Keep registrations used by other accounts. Delete only with proven exclusive ownership; preserve and report uncertain ownership. Relay identity keys and client installation strings do not establish gateway ownership. |
| Shared signed membership lists | Rebuild current member/admin/metadata lists using the existing relay signer, atomically with each channel membership removal. Preserve superseded historical events and creator attribution. Never edit a signed payload in place. |
| Multi-subject commands and membership notices | Preserve; attribution and historical-message removal remain separate. |
| Pin and unpin commands | Content cleanup removes them. A command under an hour old keeps its event ID, timestamp, kind and channel, with no author, tags or signature, so that sending it again cannot repeat a pin. A running relay removes that record on its periodic maintenance tick once the command is an hour old. The relay-signed `message_pinned` notice of a pin stays, and names the member and the command ID. |
| Imported message IDs | An erased imported message keeps its event ID, timestamp, kind and channel and its source channel and source message ID (`buzz:import-channel`, `buzz:import-id`), with no author, content or signature, so that importing again cannot restore it. Importers must send opaque IDs without personal data: the relay does not check this and accepts a value such as `alice@example.org:42`, which cleanup would then keep. |
| Deletion evidence and replay protection | Keep deletion requests, approvals, inventories, stage history, fences and replay watermarks. Watermark removal is not unfinished cleanup. |

These are explicit retention exceptions, not assertions of anonymous data.
Other people's signed references can continue to identify the deleted key.
Retaining a record must never be used to claim the deleted identity has lost
authority: repository owner checks, config-backed operator roles and live
sessions need separate enforcement and verification.

Profile rows, profile events, managed-agent definitions and archived identities
belong to profile cleanup. Independent leftover-data verification and final
coordinator wiring belong to the verifier change. The account command reports completion for its supported scope.

For supported selectors and runnable commands, see [account cleanup](operator-user-account-cleanup.md).

Never stop or restart a relay for user deletion, including rehearsals and production.
Preview is read-only. A per-community invocation must not silently mutate
deployment-global privileges or registrations.

Shared canvas revision events (kind `40100`) retain their text and author public keys. The content result lists the count of retained revisions in `excluded_event_kinds` when present.
