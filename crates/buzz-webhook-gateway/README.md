# buzz-webhook-gateway

Receives webhooks from Buildkite, GitHub, LaunchDarkly, PagerDuty, Rootly, and internal services,
verifies them, and delivers a message to the channel selected by the payload
or to each channel whose subscription matches.

```text
provider ──POST /v1/webhooks/{integration}──▶ intake: Host check, HMAC, dedupe
                                              │ webhook_gateway_deliveries
                                              ▼
                                           fan-out: channel expression or subscription filters, then render
                                              │ webhook_gateway_messages
                                              ▼
                                           forwarder: sign and publish the message, reply or edit to the community relay
```

The gateway serves webhook deliveries and owner configuration on port 8080 by default.
Kubernetes probes (`/_liveness` and `/_readiness`) and Prometheus scrapes (`/metrics`)
use the private listener on port 8081, configurable with `BUZZ_WEBHOOK_PRIVATE_ADDR`.
Readiness returns HTTP 503 during shutdown or when PostgreSQL fails to respond within
one second.

On the owner API, `PUT /v1/integrations/{id}` edits the CEL expressions.
Send a new `operation_id`, a higher `revision`, and the desired
`channel_expr`, `message_expr`, `message_data_expr`, and `group_key_expr`.
Omitting one of these four or sending `null` clears it. `mentions_expr` and
`thread_key_expr` keep their stored value when omitted, so a client that does
not know them cannot erase them. Send `null` to clear one, or a new expression
to replace it. Caller-selected delivery requires `channel_expr`. Other settings, including `provider`, `community_host`,
`delivery_mode`, and `group_key_action`, are rejected in this request.

## Configure an individually owned integration

Enable direct user management by setting `BUZZ_WEBHOOK_MANAGEMENT_ORIGINS` to a JSON
map from external HTTPS origins to community relay hosts, for example
`{"https://gateway.example.org":"community.example.org"}`. Route that origin to the
public listener behind TLS and preserve its Host header. The gateway reads the
agent's latest kind-0 profile from the mapped relay. With a remote signer it authenticates
as the source agent over WebSocket. With a local key it uses the HTTP `/query` endpoint. Apply the gateway
migrations before enabling the route.

If providers send to a shared hostname, set `BUZZ_WEBHOOK_PUBLIC_HOST` to that
hostname, such as `hooks.example.org`, and route webhook POSTs there to the
gateway. Intake requires that Host, and the owner API advertises it in
`delivery_url` with `BUZZ_WEBHOOK_PUBLIC_SCHEME` (HTTPS by default). When the
setting is absent, intake and delivery URLs use the integration's community host.
Set `BUZZ_WEBHOOK_PROVIDER_HOSTS` to a JSON map such as
`{"internal":"internal-hooks.example.org"}` to override the hostname for a
provider (`buildkite`, `github`, `launchdarkly`, `pagerduty`, `rootly`, or `internal`). That provider's integrations
accept deliveries only on its override; other providers continue to use the
shared hostname or community host. Route each configured hostname to the gateway.

Sign an empty-body `GET /v1/providers` on the management origin with the same
NIP-98 authorization as `GET /v1/integrations`. The response lists the gateway's
supported adapters, independent of their delivery hostnames. For example, each
entry in `providers` looks like `{"id":"buildkite","secret_required_on_create":false}`.
Use the ID as `provider` when registering. A false value lets the owner add the
secret later. All deliveries still require a valid signature. Older gateways
return `404` for this route.

The client provisions the source-agent directly with its hosted key service. It waits
for relay acceptance of the signed kind-0 profile carrying
`["t","buzz:integration-source"]`, then sets the delivery mode in the create request. The gateway ignores any delivery mode tag on older profiles.

Send `POST https://gateway.example.org/v1/integrations` with the user's
NIP-98 `Authorization` header. Sign the full URL, method and SHA-256 of the exact
JSON bytes. The agent must have signed its current profile and included a valid
NIP-OA `auth` tag from the same user. The relay lookup runs on every request,
including retries. A channel membership or a caller-supplied owner key cannot
establish individual ownership.

The signed-in owner can list their configurations in this community with
`GET /v1/integrations`. It returns `integrations` with `id`, `source_agent`,
`provider`, `delivery_url`, and `settings` with `revision` and `config`. The config
includes delivery mode, group action and the CEL expressions. It contains no
signing secret. Pages fit within 64 KiB, and `settings` is `null` if a single
configuration exceeds that limit. Pass the `next` UUID as `?after=…` on the next
request and include it in the signed URL. Both listing and deletion verify current ownership with the relay.
To delete one, sign an empty-body
`POST /v1/integrations/{id}/delete`. The gateway removes the configuration and
its verification secrets and returns `{"deleted":true}`. A repeat delete returns
`404`. Previously published messages and relay agent profiles are retained.

```json
{
  "operation_id": "03e657d6-aabc-4274-ab91-ab84135111b9",
  "revision": 1,
  "source_agent": "<agent public key in hex>",
  "provider": "github",
  "secret": "<provider signing secret>",
  "delivery_mode": "channel_subscriptions",
  "message_expr": "payload.action",
  "group_key_expr": "payload.issue.node_id",
  "group_key_action": "update_message"
}
```

The gateway generates an integration UUID and returns it as `id` alongside
`delivery_url`, the saved settings, revision and `has_secret`. During the
gateway's operation retention window, repeat the same signed operation with a
fresh proof to recover the original response. If the integration was deleted,
that retry returns `404`. On the owner API, the gateway resolves the source
agent from the integration ID and the community selected by the signed URL.
Send only the operation ID, revision, and desired CEL expressions to
`PUT /v1/integrations/{id}`.

GitHub and LaunchDarkly require a secret at registration. For Buildkite,
PagerDuty, and Rootly, you can register first and give the provider the returned
webhook URL. Once the provider generates the token, sign a separate
`PUT /v1/integrations/{id}/secret` with the next revision. Internal services can
also supply a secret at registration or add it later. Until a secret is saved,
intake returns `409 pending_secret`. Use the same route for immediate rotation.

```json
{
  "operation_id": "fa009678-94a3-49b7-9af0-83eba975ad2e",
  "revision": 2,
  "secret": "<provider signing secret>"
}
```

For each edit use a new operation ID and a higher revision. To retry
an edit, keep the body and integration UUID and issue a new proof
(use a unique nonce tag for same-second retries). The gateway rejects a reused
proof with 401, a different signer with 403, and a conflicting registration or
revision with 409. The provider and delivery mode are fixed at creation. Switching either requires
a new integration, agent key and webhook URL. If the relay cannot answer the ownership query, it returns 503.

Channel-owned integrations depend on the relay's proposed countersigned channel
binding. Direct user configuration currently supports individually owned agents.
Each registration binds the source agent’s `agent_pubkey` to the individual’s `owner_pubkey`.
Configure clients with the gateway’s external HTTPS origin. Use the same origin
when signing requests to the owner API.

An agent that no individual owns, such as one run for a whole team, can be
registered by an operator-listed admin. Set `BUZZ_WEBHOOK_SHARED_SOURCES` to a JSON
map from community relay hosts, as they appear in `BUZZ_WEBHOOK_MANAGEMENT_ORIGINS`,
to the shared agents and the admins allowed to register them, for example
`{"community.example.org":{"agents":["<agent hex or npub>"],"admins":["<admin hex or npub>"]}}`.
The agent must still sign its current profile with `["t","buzz:integration-source"]`,
but the profile needs no `auth` tag. A shared agent gets one registration in
total, because each agent binds to a single integration, so the gateway refuses
to start if the setting lists an agent under more than one host. The admin who
creates the registration is recorded as its owner, so only that admin can list,
edit or delete it, and another listed admin's create gets a 409. If that admin is
removed from the setting, any admin still listed for the agent can edit, rotate or
delete the registration, and an edit makes them its recorded owner. The
registration doesn't appear in their list until then, so they take its id from the
webhook URL, `/v1/webhooks/<id>`. Deliveries continue until the registration is
deleted. If the agent's profile also has an `auth` tag, its NIP-OA owner can take
the registration over from an admin, but not the other way round. This allowlist
is a stopgap until the gateway can check the agent's admins on the relay.

For custody-backed relays behind an encrypted private transport, set
`BUZZ_WEBHOOK_RELAY_WS_CONNECT_ADDR` to its trusted endpoint, such as
`relay.internal.example.org:80`. The gateway uses plaintext WebSockets to
that endpoint and keeps the public community URL for the Host header,
identity assertion and NIP-42 proof. The private transport must encrypt
and authenticate the connection between workloads.

The public intake route has a per-process fail-fast limit on requests doing
store work (`BUZZ_WEBHOOK_INTAKE_CONCURRENCY`, default 32, maximum 1024), taken
once the body is read so a slow upload holds no slot, and a whole-request deadline
(`BUZZ_WEBHOOK_INTAKE_TIMEOUT_MS`, default 10000, range 1000–120000).
Saturation and deadline expiry return HTTP 503 so senders can retry. Confirm
sender retry budgets before deployment. Verified delivery attempts share a
fixed one-minute quota per integration across gateway replicas
(`BUZZ_WEBHOOK_RATE_LIMIT_PER_MIN`, default 600); duplicate attempts count.
Configure the same quota on every replica.

## Run it locally

This walkthrough runs a relay, the gateway, and a fake GitHub webhook on one
machine. It takes about ten minutes after the first build.

### Prerequisites

- The repository's dev stack, set up once from the repository root:
  `. ./bin/activate-hermit && just setup`. That starts Postgres
  (`buzz-postgres`), Redis and MinIO in Docker.
- `curl`, `jq` and `openssl`.

Run every command below from the repository root with Hermit active.

### 1. Build

```bash
cargo build -p buzz-relay -p buzz-cli -p buzz-webhook-gateway --bins --examples
cargo build -p buzz-sdk --example compute_auth_tag
export GW=/tmp/buzz-gw && mkdir -p $GW
NIP98=./target/debug/examples/dev_nip98 BUZZ=./target/debug/buzz
```

### 2. Start a relay

The forwarder posts to `{scheme}://{community_host}/events` by default.
For local HTTP on an unprivileged port, set `BUZZ_WEBHOOK_RELAY_PORT` in the
gateway and use the same port in `BUZZ_BIND_ADDR`, `RELAY_URL` and
`BUZZ_RELAY_URL`. The integration's `community_host` remains `localhost`.

`BUZZ_WEBHOOK_RELAY_SCHEME` selects the transport scheme (default `https`).
When a private network carries HTTP to a relay whose public address is HTTPS,
set `BUZZ_WEBHOOK_RELAY_SCHEME=http` and `BUZZ_WEBHOOK_RELAY_AUTH_SCHEME=https`.
The latter controls signed relay addresses and defaults to the transport scheme.
An HTTPS transport with HTTP authentication, or an HTTPS authentication override
with `BUZZ_WEBHOOK_RELAY_PORT`, is rejected.

```bash
(set -a && . ./.env && set +a && \
 BUZZ_BIND_ADDR=0.0.0.0:80 RELAY_URL=ws://localhost BUZZ_AUTO_MIGRATE=true BUZZ_PUSH_ENABLED=false \
 nohup ./target/debug/buzz-relay > $GW/relay.log 2>&1 &)
curl -s -H 'Accept: application/nostr+json' http://localhost/ | jq -c '{name, self}'
```

### 3. Create keys

Create throwaway keys for the source agent and its owner. The local gateway signs
messages with the source agent’s key.

```bash
umask 077
for name in gateway owner; do
  $NIP98 keygen > $GW/$name.keys
  sed -n 's/^secret_key=//p' $GW/$name.keys > $GW/$name.sk
  sed -n 's/^public_key=//p' $GW/$name.keys > $GW/$name.pk
done
```

### 4. Create the gateway database and start the gateway

Use a fresh gateway database for this undeployed spike. The initial migration
has changed, so a database initialized from the earlier spike has a different
SQLx checksum. Migrations run with the admin role from `.env`. The gateway
runs as a separate role with a generated password.

```bash
ADMIN_URL=$(sed -n 's/^DATABASE_URL=//p' .env | sed 's#/[^/]*$#/buzz_gateway#')
openssl rand -hex 16 > $GW/runtime.password
openssl rand -base64 32 > $GW/keyring
RUNTIME_URL=$(echo "$ADMIN_URL" | sed "s#//[^@]*@#//gateway_runtime:$(cat $GW/runtime.password)@#")

docker exec buzz-postgres psql -U buzz -c "CREATE DATABASE buzz_gateway" \
  -c "CREATE ROLE gateway_runtime LOGIN PASSWORD '$(cat $GW/runtime.password)'"
DATABASE_URL=$ADMIN_URL BUZZ_WEBHOOK_RUNTIME_DATABASE_ROLE=gateway_runtime \
  ./target/debug/buzz-webhook-gateway --migrate-only

DATABASE_URL=$RUNTIME_URL \
BUZZ_WEBHOOK_LISTEN_ADDR=127.0.0.1:8480 \
BUZZ_WEBHOOK_PRIVATE_ADDR=127.0.0.1:8081 \
BUZZ_WEBHOOK_SIGNING_KEY=$(cat $GW/gateway.sk) \
BUZZ_WEBHOOK_SECRET_KEYRING="k1:$(cat $GW/keyring)" \
BUZZ_WEBHOOK_MANAGEMENT_ORIGINS='{"https://gateway.example.org":"localhost"}' \
BUZZ_WEBHOOK_RELAY_SCHEME=http BUZZ_WEBHOOK_PUBLIC_SCHEME=http RUST_LOG=info \
  nohup ./target/debug/buzz-webhook-gateway > $GW/gateway.log 2>&1 &
sleep 2 && curl -s http://127.0.0.1:8081/_readiness
```

The local example uses port 8480 for intake and management requests, and port 8081 for health and metrics.

### 5. Create a channel

```bash
export BUZZ_RELAY_URL=http://localhost
CHANNEL=$(BUZZ_PRIVATE_KEY=$(cat $GW/owner.sk) $BUZZ --format json channels create \
  --name webhook-test --visibility open --type stream | jq -r '.channel_id // .id')
echo $CHANNEL
```

Add the posting key to the channel so the gateway discovers its subscription.

```bash
AGENT=$(cat "$GW/gateway.pk")
OWNER=$(cat "$GW/owner.sk")
BUZZ_PRIVATE_KEY="$OWNER" "$BUZZ" channels add-member --channel "$CHANNEL" --pubkey "$AGENT" --role bot
```

### 6. Create an integration, its secret and a subscription

Publish the source agent’s profile with its owner’s attestation. Then sign
the integration request as the owner. For this local test, send the external
HTTPS origin’s Host header directly to the loopback listener.

```bash
BUZZ_AUTH_TAG=$(./target/debug/examples/compute_auth_tag "$OWNER" "$AGENT" kind=0) \
  BUZZ_PRIVATE_KEY=$(cat "$GW/gateway.sk") "$BUZZ" raw publish --kind 0 \
  --content '{}' --tag '["t","buzz:integration-source"]'

openssl rand -hex 20 > "$GW/github.secret"
jq -nc --arg op "$(uuidgen)" --arg agent "$AGENT" --arg secret "$(cat "$GW/github.secret")" '{
  operation_id: $op, revision: 1, source_agent: $agent, provider: "github",
  secret: $secret, delivery_mode: "channel_subscriptions",
  message_expr: "\"PR #\" + string(payload.number) + \" opened: \" + payload.pull_request.title"
}' > "$GW/body.json"
PROOF=$("$NIP98" sign "$OWNER" POST https://gateway.example.org/v1/integrations "$GW/body.json")
INTEGRATION=$(curl -fsS http://127.0.0.1:8480/v1/integrations \
  -H 'Host: gateway.example.org' -H 'Content-Type: application/json' \
  -H "Authorization: $PROOF" --data-binary @"$GW/body.json" | jq -er .id)
BUZZ_PRIVATE_KEY="$OWNER" ./target/debug/examples/webhook_subscription \
  "$BUZZ_RELAY_URL" "$CHANNEL" "$AGENT" create 'event.type == "pull_request.opened"'
```

The integration's `message_expr` and each subscription's `filter` are CEL
over `event` (`provider` and `type`, for example `pull_request.opened`) and
`payload` (the webhook body). Use `true` as the artifact filter to match every
delivery. Each matching channel receives the integration's message. The default
message is `<provider>: <type>`.

An integration also stores `delivery_mode` (`channel_subscriptions`, the
default, or `caller_selects_channel`, which requires `channel_expr`),
`message_data_expr`, `group_key_expr` and `group_key_action`. The group action
controls what happens when another delivery has the same key in the same channel.

- `reply_in_thread` (default) posts a reply in the original thread.
- `update_message` edits the original message.

For example, a PagerDuty integration can set
`group_key_expr` to `payload.event.data.id` to group an incident's lifecycle.
The first successful delivery starts the thread. Subsequent deliveries with
that key target its original message. Each integration and channel has its
own groups. Idle groups expire after the gateway retention period (14 days by
default). Omitting `group_key_expr` posts each match as a new message.

Two more optional expressions shape a delivery's event:

- `mentions_expr` evaluates to a list of strings, or null. Each entry is a
  64-character hex pubkey or an `npub1...`. Each person becomes a
  `["p", <hex>]` tag on the event the delivery produces as a root or a thread
  reply, so clients notify them. An edit carries no `p` tags. The message text does not change.
  The gateway does not resolve usernames: the caller looks up pubkeys itself.
  It does not check pubkeys against channel membership. Any other entry,
  including a username or a pubkey that is not a valid secp256k1 x-only point, is skipped and never fails the delivery. The gateway
  counts entries in `webhook_gateway_mentions_total{outcome}` (`tagged`,
  `invalid`, `dropped_by_signer`). The list is deduplicated and capped at 50. The gateway computes
  it once, at fan-out, and stores the pubkeys on the message, so every resend
  signs the same event. With remote custody, the custodian receives
  `mention_pubkeys` in the `sign-message` request and must sign exactly those
  `p` tags. A custodian that signs no `p` tags is still accepted; see the
  remote signing contract.
- `thread_key_expr` evaluates to a string, or null. A non-empty key posts the
  delivery as a reply (kind 9 with an `e` tag marked `reply`) under the root
  message of the group that has this key in the same integration and channel,
  whatever `group_key_action` is. A card that updates in place can therefore
  collect replies. The reply waits until that root is delivered, as follow-ups
  do. It joins no group of its own, and `group_key_expr` is ignored for it. To
  keep the root ahead of the reply, the gateway fans out the deliveries of an
  integration with `thread_key_expr` one at a time, in the order received. If
  no live group has the key (it never existed, or it expired), the gateway
  does not post. The message ends as `failed` with an error that starts with
  `skipped:`. A null or empty key leaves the delivery unchanged.

For caller-selected routing, set `delivery_mode` to `caller_selects_channel`,
`channel_expr` to `payload.destination_channel_id`, and `message_expr` to
`payload.message`. For example, a verified webhook body of
`{"destination_channel_id":"d14c01c8-aa35-4e30-8c73-85ffe089f35a","message":"Build passed"}`
queues one message with that channel's `h` tag. Subscriptions are ignored in
this mode. A missing value, non-string, malformed UUID or nil UUID fails the
delivery and records the error in its timeline. Before posting, the gateway
checks whether the registered agent belongs to that channel. If absent, it
submits a signed NIP-29 join request (kind 9021) as the agent. The relay's
ordinary self-join and posting rules apply. A private channel therefore needs
to invite the agent first.

The gateway checks the relay's published kind-39002 roster before sending the post.
The relay updates that roster separately from its membership table, so it can lag
a join or removal. A private-channel self-join refusal retries within the delivery
budget to allow an invitation to appear in the roster. Other explicit join refusals
fail the message. A lost join
acknowledgment or an unavailable roster read retries through the outbox with
the same join timestamp. If the relay accepts the join and the agent is
still absent, the next attempt uses a fresh join timestamp so the relay can
apply the membership write. The post retains its own signing timestamp.

Caller-selected routing requires a source-agent registration. In both routing modes,
a registered integration publishes with its bound agent’s key. The person who
owns the agent authorizes registration. Their key grants no signing authority
for channel posts. A future channel-owned agent can use the same routing and
publishing path once its ownership and management permissions can be verified.
A message carries the rendered `message_data_expr` as compact JSON in its
signed `message-data` tag.

### Remote source-agent signing

Set `BUZZ_WEBHOOK_SIGNER_URL` to the trusted HTTP API directory of the custodian,
for example `https://custody.example.org/v1/webhooks/`. Configure the gateway's
workload identity and authenticated transport to that service in the deployment.
The custodian authorizes that identity for each requested agent.

The gateway sends JSON POST requests relative to the configured directory:

| Path | Request | Response |
| --- | --- | --- |
| `sign-message` | `agent_pubkey`, `channel_id`, Unix-seconds `created_at`, and `post: {content, operation_id}` | `post: {event_id, event_json}` where `event_json` is the serialized signed event |
| `sign-join` | `agent_pubkey`, `channel_id`, Unix-seconds `created_at` | `event_id` and `event_json` for the signed NIP-29 join request |
| `relay-assertion` | `agent_pubkey`, `community_url` (canonical WebSocket origin) | `assertion` containing the agent's NIP-FI bearer token |
| `sign-relay-auth` | `agent_pubkey`, `community_url`, `challenge` | `event_id` and `event_json` for the signed NIP-42 challenge |

For a missing membership, the gateway calls `sign-join`. The signed event must
be an empty kind 9021 with the requested `created_at` and exactly one `h` tag
naming the requested channel. A repeated request for the same agent, channel
and timestamp must produce the same event ID. Remote custodians need this
endpoint to support joining provider-selected destinations.

The post carries a channel `h` tag and a `nonce` containing the operation UUID
or its lowercase SHA-256 digest. Grouped replies also send `post.root_event_id`.
A post with mentions also sends `post.mention_pubkeys`, a list of hex pubkeys.
The signed event must carry one `["p", <hex>]` tag per entry, in the same order,
and no other `p` tag. A post without mentions and an edit must carry no `p` tag.
A custodian that predates this field signs no `p` tags. The gateway still
accepts its event, drops the mentions, and counts them as `dropped_by_signer`.
Edits send an `edit` object with `target_event_id`, `content`, and its own
`operation_id`, and receive the signed event under `edit`.
When present, either object also carries `message_data_json`. The signed event
must contain exactly one `message-data` tag with that string. When the field is
absent, the signed event must omit the tag.

The gateway verifies the returned event and measures its serialized WebSocket
frame. Frames over 512 KiB fail the outbox row before the gateway saves or
sends the event. For events within the limit, the gateway saves the signed
event before publication and reuses it on retry. If its timestamp expires, the gateway checks
the relay for its ID before requesting a fresh signature. The same agent
authenticates the profile and subscription reads. Each gateway process shares one
WebSocket per community and remote source agent across subscription updates,
message publication and finite queries. Caller-selected delivery opens it on
demand. Active sockets renew admission within 15 minutes. The local-key
forwarder uses HTTP `POST /events`. Each new remote socket receives a fresh
assertion in its `Nostr-Federated-Identity` upgrade header. For a relay that
uses NIP-42 alone, set `BUZZ_WEBHOOK_SIGNER_ASSERTIONS=false`.

A remote-only deployment can omit `BUZZ_WEBHOOK_SIGNING_KEY`. When both are
configured, the local key serves legacy registrations without a bound agent.
An HTTP 413 from `sign-message` fails the outbox row on the first attempt.
Transient custody failures such as HTTP 503 retry with backoff.

### 7. Send a webhook

This signs a body the way GitHub does. The `Host` header must equal the
integration's `community_host`, so send it to `localhost`, not `127.0.0.1`.

```bash
BODY='{"action":"opened","number":42,"pull_request":{"title":"Fix the build"}}'
curl -s -X POST http://localhost:8480/v1/webhooks/$INTEGRATION \
  -H 'Content-Type: application/json' \
  -H 'X-GitHub-Event: pull_request' -H "X-GitHub-Delivery: $(uuidgen)" \
  -H "X-Hub-Signature-256: sha256=$(printf '%s' "$BODY" | openssl dgst -sha256 -hmac "$(cat $GW/github.secret)" -hex | awk '{print $NF}')" \
  --data-binary "$BODY"; echo
```

The gateway answers `202` with `"state":"queued"`. A repeated delivery ID
answers `duplicate`; a bad signature answers `401`.

### 8. Check the result

```bash
BUZZ_PRIVATE_KEY=$(cat $GW/owner.sk) $BUZZ --format compact messages get --channel $CHANNEL --limit 5
```

The channel shows `PR #42 opened: Fix the build`. A message the relay refused, or whose
message expression failed, is counted as failed; its error is in
`webhook_gateway_messages.last_error`:

```bash
docker exec buzz-postgres psql -U buzz -d buzz_gateway \
  -c "SELECT subscription_id, state, attempts, content, last_error FROM webhook_gateway_messages"
```

## Experimental channel-name fallback

Upgrade all community relays first. Check that each relay advertises
`buzz-channel-name` in NIP-11 `supported_extensions` and serves the
[listed channel lookup](../../NOSTR.md#listed-channel-lookup).
Run the gateway migrations before starting the new binary. To enable the
fallback for one signed `internal` integration, set both
`BUZZ_WEBHOOK_CHANNEL_NAMES_INTEGRATION` (integration UUID) and
`BUZZ_WEBHOOK_CHANNEL_NAMES_RELAY_PUBKEY` (trusted relay public key).
Check the key against the community relay’s NIP-11 `self` at setup and
on key rotation. Leave both unset to disable the feature. Existing bindings
remain in PostgreSQL when disabled.

Use `caller_selects_channel` with `channel_expr` set to `payload.channel_id`.
A present `channel_id` always takes precedence. An invalid one fails delivery.
Only if absent does the gateway use a string `channel_name`, such as
`"#build-alerts"`. Matching ignores one leading # and ASCII case. The first
match must be a unique, visible, listed, active public stream or forum.
Channels with admin-only adds carry the NIP-29 `closed` flag and are excluded.
Missing or ambiguous names fail during processing after intake. Check the
delivery timeline. The intake acknowledgement alone does not prove delivery.

On a cold miss the gateway requests signed metadata by name and verifies the
relay signature, name and visibility before saving the binding. Later sends use
that UUID for the same community, integration, agent and normalized name, even
after a rename or reuse of the old name. The normal membership and posting
checks still apply. To target the replacement explicitly, supply its UUID. The
gateway never
automatically redirects alerts to a new channel with the same name.

For a name-only sender, verify the replacement UUID and posting permissions
first. Pause the sender, drain pending deliveries and stop every gateway
process for this deployment to clear in-memory bindings. In the gateway
database, remove only the old binding using these parameters in order:
community host, integration UUID, agent public key (hex), normalized name
and old channel UUID.

```sql
DELETE FROM webhook_gateway_channel_name_bindings
WHERE community_host = $1 AND integration_id = $2 AND agent = $3
  AND channel_name = $4 AND channel_id = $5
RETURNING channel_id;
```

Verify that exactly the old UUID was returned. Restart all gateway processes
and send one test delivery. Confirm the saved UUID and the destination
before resuming traffic.

Only enable this for a trusted sender that authorizes the requested
destination. A name is a routing hint, not an authorization check.
The gateway keeps up to 1,024 positive bindings per process. Concurrent
requests for the same new name share a successful lookup in that process.
A cache miss checks PostgreSQL first. Each process remembers up to 64
recent missing or ambiguous names for five seconds. During that window a
newly created channel may still appear missing. The gateway retries transient
failures, including an older relay's empty response and missing or stale signed
metadata, without caching them.

Each lookup has eight seconds, including time waiting for other lookups.
No check makes the read and a concurrent rename atomic.
Use a UUID for sensitive destinations or when a precise binding is required.

## Channel-owned subscriptions

In `channel_subscriptions` mode, the gateway syncs the current NIP-AR
artifacts from the posting agent's channels. It caches their rules in memory
and rebuilds the cache from the relay after a restart. A delivery waits for a
ready snapshot before fan-out. Once a message is queued, its outbox row
survives rule changes and gateway restarts.

The `webhook.subscription` artifact uses [NIP-AR](../../docs/nips/NIP-AR.md)
kind 45010, the receiving channel as `h`, and the posting agent's lowercase
hex public key in `p`. Its deterministic UUIDv8 uses the channel, type, and
the same public key as the derivation key. The payload is
`{"version":1,"filter":"<CEL>","transform":"<CEL>"}`. The transform is optional
and is compiled and cached for the spike. Delivery uses the integration's
existing message expression. Anyone who can post in the channel can write
its record, including other community members in an open channel.

### Verify with a local relay

1. Follow steps 1–6 above, with these substitutions:
   - Run the relay with `BUZZ_BIND_ADDR=127.0.0.1:18090`,
     `RELAY_URL=ws://localhost:18090` and a free `BUZZ_HEALTH_PORT`
     such as 18080. Keep the relay in a separate terminal to restart it later.
   - Start the gateway with `BUZZ_WEBHOOK_RELAY_PORT=18090` and
     `RUST_LOG=buzz_webhook_gateway=debug`. Set
     `BUZZ_RELAY_URL=http://localhost:18090` for CLI commands.
   - In step 6, create the integration and secret. Defer the artifact creation
     until the first webhook below has completed.

   ```bash
   artifact() {
     BUZZ_PRIVATE_KEY="$OWNER" ./target/debug/examples/webhook_subscription \
       "$BUZZ_RELAY_URL" "$CHANNEL" "$AGENT" "$@"
   }
   webhook() {
     local body signature
     body=$(jq -nc --arg action "$1" \
       '{action:$action,number:42,pull_request:{title:"Example"}}')
     signature=$(printf '%s' "$body" | openssl dgst -sha256 \
       -hmac "$(cat "$GW/github.secret")" | awk '{print $NF}')
     curl -fsS "http://localhost:8480/v1/webhooks/$INTEGRATION" \
       -H 'Content-Type: application/json' -H 'X-GitHub-Event: pull_request' \
       -H "X-GitHub-Delivery: $2" -H "X-Hub-Signature-256: sha256=$signature" \
       --data-binary "$body"
   }
   delivery() {
     docker exec -i buzz-postgres psql -U buzz -d buzz_gateway \
       -v integration="$INTEGRATION" -v delivery="$1" <<'SQL'
   SELECT d.state, count(*) FILTER (WHERE m.state = 'queued') AS queued,
          count(*) FILTER (WHERE m.state = 'accepted') AS accepted
   FROM webhook_gateway_deliveries d LEFT JOIN webhook_gateway_messages m
     USING (integration_id, delivery_id)
   WHERE d.integration_id = :'integration' AND d.delivery_id = :'delivery'
   GROUP BY d.state;
   SQL
   }
   ```

2. Send each webhook and poll `delivery <label>` until its state is
   `accepted` and `queued` is zero. The accepted message counts
   should be 0 before creation, 1 for the matching request and 0 for the
   nonmatching request. Verify the signed kind-9 messages with
   `BUZZ_PRIVATE_KEY="$OWNER" "$BUZZ" messages get --channel "$CHANNEL"`.

   ```bash
   webhook opened before-create
   HEAD_ID=$(artifact create 'event.type == "pull_request.opened"' 'payload')
   webhook opened created-matching
   webhook closed created-nonmatching

   HEAD_ID=$(artifact update "$HEAD_ID" 'event.type == "pull_request.closed"')
   webhook opened updated-nonmatching
   webhook closed updated-matching

   HEAD_ID=$(artifact delete "$HEAD_ID")
   webhook closed after-delete
   HEAD_ID=$(artifact restore "$HEAD_ID" 'event.type == "pull_request.closed"')
   webhook closed restored-matching
   ```

   Expect 0 for `updated-nonmatching` and `after-delete`, and 1 for
   `updated-matching` and `restored-matching`. Poll between each operation
   and its successor to observe each revision.

3. Remove and then re-add the agent. Wait for each
   `webhook channel subscriptions synced` entry in the gateway log before
   sending the next request. Expect 0 after removal even in an open channel,
   and 1 after re-adding.

   ```bash
   BUZZ_PRIVATE_KEY="$OWNER" "$BUZZ" channels remove-member \
     --channel "$CHANNEL" --pubkey "$AGENT"
   # After the log reports zero rules.
   webhook closed after-member-remove
   BUZZ_PRIVATE_KEY="$OWNER" "$BUZZ" channels add-member \
     --channel "$CHANNEL" --pubkey "$AGENT" --role bot
   # After the log reports one rule.
   webhook closed after-member-add
   ```

4. Stop the relay from its terminal and restart the same command with the
   same database and key. Keep the gateway running. After a new sync reports
   one rule, run `webhook closed after-relay-restart` and expect 1.
5. Restart the gateway with the same keyring, then send
   `webhook closed after-gateway-restart`. Expect one message after the gateway
   rebuilds its subscriptions from the relay.

### Other providers

Buildkite integrations use `"provider":"buildkite"` with the webhook token as
the integration secret and HMAC signature mode enabled. Select `build.finished`
on the Buildkite notification and limit its pipelines there. The gateway verifies
`X-Buildkite-Signature` over the dispatch timestamp and raw body, rejects stale
requests, and deduplicates identical signed bodies. Filters and message expressions
can use `event.type`, `payload.pipeline`, and `payload.build`.
Buildkite's log shows its initial `ping` as a failed delivery, and the response
tells you which step is pending. Before the token is saved, every delivery returns
`409 pending_secret`. Once it is saved, a correctly signed `ping` returns
`400 invalid_delivery`, as does any other event type except `build.finished`.

LaunchDarkly integrations use `"provider":"launchdarkly"` with the webhook's
signing secret. Enable signing in LaunchDarkly: the gateway verifies the raw
`X-LD-Signature` HMAC-SHA256 hex digest and rejects unsigned deliveries. It
accepts only change-history entries with `kind` equal to `flag`, uses their
authenticated `_id` for deduplication, and sets `event.type` to `flag`. Other
entry kinds return `400 invalid_delivery`. LaunchDarkly does not sign a dispatch timestamp;
deduplication is limited to the gateway's delivery retention window.

Choose fields carefully: flag targeting rules and change descriptions may contain
sensitive data. For a non-sensitive flag name, a subscription filter
`event.type == "flag"` and message expression `"Flag changed: " + payload.name`
post only the name. Confirm that field is appropriate for the destination channel.
See [LaunchDarkly webhook documentation](https://launchdarkly.com/docs/home/integrations/webhooks)
for the signing and payload contract.

PagerDuty integrations use `"provider":"pagerduty"`. Sign the body with
`X-PagerDuty-Signature: v1=<hex HMAC-SHA256>`. The delivery ID is
`event.id`, and the event type is `event.event_type`, for example
`incident.triggered`.

Rootly integrations use `"provider":"rootly"`. Rootly generates the signing secret
when you create the webhook endpoint and shows it once, so create the registration
first, point the Rootly endpoint at the returned webhook URL, and add the secret with
`PUT /v1/integrations/{id}/secret`. The gateway verifies
`X-Rootly-Signature: t=<unix seconds>,v1=<hex>`, an HMAC-SHA256 of the `t` value
immediately followed by the raw body (no separator). Rootly sends no delivery-id header:
the delivery ID is `event.id` and the event type is `event.type`, for example
`incident.created`, from the `{"event":{"id","type","issued_at"},"data":{...}}`
envelope. Rootly resends the same payload on retry, so the repeated `event.id` is
reported as a duplicate. Rootly retries after 15 seconds, 1 minute and 5 minutes and
does not document whether `t` is refreshed, so the gateway accepts a `t` within 15
minutes of the current time in either direction even when
`BUZZ_WEBHOOK_TIMESTAMP_TOLERANCE_SECS` is lower (a higher setting still applies).
Filters and message expressions can use `event.type`, `payload.event`, and
`payload.data`.

Internal services use `"provider":"internal"`. Use the delivery URL as issued.
The integration ID must be a lowercase, hyphenated UUID with no percent escapes
so path-based access rules and the gateway agree on the URL. Other spellings
of the same ID return 404.

Send `X-Internal-Signature: v1=<hex HMAC-SHA256>`,
computed over the exact request body with the integration's secret. During rotation,
the header can carry up to eight comma-separated `v1=<hex>` signatures.

The only required JSON field is a top-level string `event_id`. Reuse it when retrying
a delivery. Other fields are available to subscription filters and message expressions
under `payload`, for example `payload.result`. The gateway sets `event.type` to
`webhook` for all internal deliveries.

```json
{"event_id":"build-42","result":"passed"}
```

## Limits

- **Channel-owned subscriptions** page through 1,000 memberships at a time.
  When the first page is full, the gateway repeats the scan using the relay's
  `until` and `before_id` cursors. It retries if the two channel sets differ.
  Each live rule watch covers up to 250 channels. A shared custodian socket
  reserves one of its 64 slots for membership changes and one for delivery
  checks and recovery. That leaves 62 rule watches for **15,500 channels**.
  Above this limit, the gateway retries the entire sync and keeps channel-owned
  rules unavailable for that identity until its membership count drops.

- **Local-key mode** uses one identity and sends NIP-98 proofs on relay HTTP
  requests. Communities enforcing NIP-FI require the remote signer with agent assertions.
- **Buzz 1.0 needs TLS.** The Buzz 1.0 desktop app only connects to
  `wss://` relays. To watch messages there, put TLS in front of the relay:
  - a certificate for `localhost` that your OS trusts;
  - a proxy on port 443 to port 80;
  - the relay restarted with `RELAY_URL=wss://localhost`;
  - the gateway restarted with `BUZZ_WEBHOOK_RELAY_SCHEME=https`.

  The relay derives the NIP-42 and NIP-98 URLs it expects from `RELAY_URL`, so
  the gateway has to use `https` too.

## Clean up

```bash
pkill -f target/debug/buzz-webhook-gateway; pkill -f target/debug/buzz-relay
docker exec buzz-postgres psql -U buzz -c "DROP DATABASE buzz_gateway" -c "DROP ROLE gateway_runtime"
rm -rf /tmp/buzz-gw
```

## Container image

From the repository root, build the image and run its PostgreSQL smoke test.

```sh
docker build -f Dockerfile.webhook-gateway -t buzz-webhook-gateway:local .
scripts/smoke-webhook-gateway-image.sh buzz-webhook-gateway:local
```

The Webhook gateway image and chart workflow builds and tests Linux amd64 and arm64 images.
On relevant pushes to `main`, it publishes them together as
`ghcr.io/block/buzz-webhook-gateway:sha-<full-commit>`. The workflow summary
includes the multi-architecture digest for pinning a deployment.

The workflow also publishes a [Helm chart](../../deploy/charts/buzz-webhook-gateway/README.md) configured to use the image from the same commit.

### Upgrade across the 64-bit advisory lock change

Stop all gateway replicas that share the database before starting replicas with
the new lock key. For Helm, scale the gateway to `replicaCount: 0`, wait for all
gateway pods to exit, then upgrade the image and restore the replica count.
Apply the same sequence when rolling back across this change. Admission,
rotation, and deletion coordinate only when every replica uses the same key.

### Upgrade before configuring `thread_key_expr` or `mentions_expr`

Finish rolling out every replica before you set `thread_key_expr` or
`mentions_expr` on any integration. A replica from before this change claims
queued thread replies as ordinary messages and posts them unthreaded, with no
`e` or `p` tags. Its fan-out also evaluates `group_key_expr` and ignores
`thread_key_expr`. Before you roll back after adopting either expression,
send `null` for both on every integration and wait until the queued messages drain.
