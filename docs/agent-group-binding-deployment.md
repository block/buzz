# Agent group binding deployment

A group can own an agent key through [NIP-OA group ownership](nips/NIP-OA.md#group-ownership). The relay stores the binding in `agent_group_bindings` (migration `20261209180420_agent_group_bindings.sql`). Two process startup settings default to false.

- `BUZZ_AGENT_BINDINGS` exposes `POST /agent-bindings` for signed binding requests.
- `BUZZ_GROUP_AGENT_ADMISSION` lets a bound key authenticate with a verified workload assertion. A bound key needs an active binding in the request community. If the binding records a workload subject, the assertion subject must match it exactly.

Configure a separate issuer in `BUZZ_NIP_FI_ISSUERS` with `"token_class": "at+jwt"` and a subject classifier such as `"subject_class": {"marker_claim": "sub_type", "client_subject_values": ["workload"]}`. List the issuer only in the intended community's `authorized_issuers`. The assertion's `aud` is that community's canonical URI. The issuer sets `sub` to the SPIFFE ID and `nostr_pubkey` to the enrolled 32-byte Nostr key in lowercase hex. It includes a `client_id` and the configured marker. The key holder proves possession with the normal NIP-42 or NIP-98 flow.

Use NIP-FI enforce mode for the pilot. A group owner, admin, or member with the destination's existing add permission explicitly invites the agent to each channel.

## Enable a pilot

Enable `BUZZ_AGENT_BINDINGS` only in test deployments until the bind route permits shared agents to bind only to groups their operator provisioned. Today the route accepts any live group where the caller is an owner, admin, or member. Restricting group creation alone would still leave existing groups eligible.

1. Apply the binding migration. Upgrade every deletion executor to a build that knows the table, or suspend the executors and let in-flight jobs finish.
2. Deploy Groups v1 and group creation. Before enabling either pilot flag, verify that every serving relay enforces bindings at admission and that the bind route accepts only groups provisioned for shared agents. Check group creation on the target relay.
3. Set both flags only on the intended deployment. Add the workload issuer to the target community's allowlist. Keep any other communities on the existing issuer policies.
4. With a signed request, bind a fresh agent key. Invite it to one channel. Confirm signed HTTP and WebSocket admission and an accepted post there. Confirm an ordinary invite claim and a post in a second, uninvited channel are denied.

## Stop a pilot

1. Archive the pilot groups to suspend their bindings and disconnect their current sockets.
2. Unset both flags and remove the pilot issuer from the community allowlist. Roll the relay deployment and confirm every serving instance has the updated configuration.
3. Verify a bound key cannot authenticate with its remaining assertion. Verify a previously connected pilot socket is closed and ordinary human and personal-agent access still works.
4. Keep the binding table and use only releases that enforce existing bindings when rolling back the relay. The rollout stops new access while preserving binding records and revocation state.
