# Relay settings

Generated from `crates/buzz-relay/src/settings/mod.rs` by `just relay-settings-doc`; do not edit.

## Live settings

A provider value wins when it passes the setting's check, then the env var, then the default.

| Env var | Provider key | Scope | Type | Default | Description |
| --- | --- | --- | --- | --- | --- |
| `BUZZ_CONCURRENCY_HISTORY_READS` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_CONCURRENCY_HISTORY_READS`) | `buzz.relay.concurrency.history-reads` | Process | integer | `0` | Concurrent history reads; 0 or below is unlimited. |
| `BUZZ_CONCURRENCY_AUTH` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_CONCURRENCY_AUTH`) | `buzz.relay.concurrency.auth` | Process | integer | `0` | Concurrent auth checks; 0 or below is unlimited. |
| `BUZZ_CONCURRENCY_STRONG_READS` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_CONCURRENCY_STRONG_READS`) | `buzz.relay.concurrency.strong-reads` | Process | integer | `0` | Concurrent strongly consistent reads; 0 or below is unlimited. |
| `BUZZ_SCHEDULED_SENDS_ENABLED` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_SCHEDULED_SENDS_ENABLED`) | `buzz.relay.scheduled-sends.enabled` | Community | bool | `false` | Release scheduled messages. |
| `BUZZ_SCHEDULED_SENDS_ACCEPTING` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_SCHEDULED_SENDS_ACCEPTING`) | `buzz.relay.scheduled-sends.accepting` | Community | bool | `false` | Accept new scheduled messages. |
| `BUZZ_SEARCH_BACKEND` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_BACKEND`) | `buzz.relay.search.backend` | Process | enum | `postgres` | Search backend: 0 postgres, 1 shadow, 2 opensearch (the env var also accepts the names). |
| `BUZZ_SEARCH_SHADOW_SAMPLE_PERCENT` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_SHADOW_SAMPLE_PERCENT`) | `buzz.relay.search.shadow-sample-percent` | Process | integer | `100` | Percent of searches mirrored in shadow mode, clamped to 0..=100. |
| `BUZZ_SEARCH_INDEXER_WORKER_LIMIT` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_INDEXER_WORKERS`) | `buzz.relay.search.indexer-workers` | Process | integer | `0` | Lowers the indexer's drain workers below BUZZ_SEARCH_INDEXER_WORKERS; 0 or below means that count. |
| `BUZZ_SEARCH_BACKFILL_ENABLED` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_BACKFILL_ENABLED`) | `buzz.relay.search.backfill-enabled` | Process | bool | `true` | false pauses search backfill; new messages still index. |
| `BUZZ_SEARCH_INDEXER_ENABLED` (legacy alias `BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_INDEXER_ENABLED`) | `buzz.relay.search.indexer-enabled` | Process | bool | `true` | false pauses all search indexing; the outbox keeps its rows. |
| `BUZZ_RATE_LIMIT_HUMAN_MESSAGES_PER_MIN` | `buzz.relay.rate-limits.human-messages-per-min` | Community | positive integer | `60` | Messages per minute per human pubkey. |
| `BUZZ_RATE_LIMIT_AGENT_STANDARD_MESSAGES_PER_MIN` | `buzz.relay.rate-limits.agent-standard-messages-per-min` | Community | positive integer | `120` | Messages per minute per standard agent. |
| `BUZZ_RATE_LIMIT_AGENT_ELEVATED_MESSAGES_PER_MIN` | `buzz.relay.rate-limits.agent-elevated-messages-per-min` | Community | positive integer | `300` | Messages per minute per elevated agent, floored at the standard limit. |
| `BUZZ_RATE_LIMIT_AGENT_PLATFORM_MESSAGES_PER_MIN` | `buzz.relay.rate-limits.agent-platform-messages-per-min` | Community | positive integer | `600` | Messages per minute per platform agent, floored at the elevated limit. |
| `BUZZ_RATE_LIMIT_HUMAN_WS_EVENTS_PER_SEC` | `buzz.relay.rate-limits.human-ws-events-per-sec` | Community | positive integer | `10` | WebSocket events per second for each pubkey (humans and agents) in a community, shared across its connections; enforced as 5x this value per fixed 5-second window. |
| `BUZZ_RATE_LIMIT_HUMAN_API_CALLS_PER_MIN` | `buzz.relay.rate-limits.human-api-calls-per-min` | Community | positive integer | `300` | REST API calls per minute for each pubkey (humans and agents) in a community. |
| `BUZZ_RATE_LIMIT_GIF_SEARCHES_PER_MIN` | `buzz.relay.rate-limits.gif-searches-per-min` | Community | positive integer | `30` | GIF searches per minute per pubkey. |

## Startup settings

Read once at startup.

### Server

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_BIND_ADDR` | `0.0.0.0:3000` | Listen address for WebSocket and HTTP. |
| `RELAY_URL` | `ws://localhost:3000` | Public WebSocket URL of the relay; its host is the relay's identity. |
| `BUZZ_PAIRING_RELAY_URL` | `not set` | Relay URL advertised for device pairing, when it differs from RELAY_URL. |
| `BUZZ_WEBHOOK_GATEWAY_API` | `not set` | HTTPS origin of the webhook gateway API advertised to clients. |
| `BUZZ_MAX_CONNECTIONS` | `10000` | Maximum concurrent WebSocket connections. |
| `BUZZ_MAX_CONCURRENT_HANDLERS` | `1024` | Maximum concurrently running message handlers. |
| `BUZZ_SEND_BUFFER` | `1000` | Per-connection outbound message buffer. |
| `BUZZ_MAX_FRAME_BYTES` | `524288` | Maximum WebSocket frame size in bytes. |
| `BUZZ_SLOW_CLIENT_GRACE_LIMIT` | `15` | Full-buffer sends tolerated before a slow client is dropped. |
| `BUZZ_CLIENT_IP_HEADER` | `not set` | Header carrying the client IP from a trusted proxy; empty turns it off. |
| `BUZZ_CORS_ORIGINS` | `not set` | Comma-separated allowed CORS origins. |
| `BUZZ_RELAY_PRIVATE_KEY` | secret | Relay signing key; a random key is generated when unset. |
| `BUZZ_UDS_PATH` | `not set` | Also listen on this Unix domain socket. |
| `BUZZ_HEALTH_PORT` | `8080` | Health check port. |
| `BUZZ_METRICS_PORT` | `9102` | Prometheus metrics port. |
| `BUZZ_DRAIN_JITTER_MS` | `0` | Spread connection closes on drain over this many ms (capped); 0 is off. |
| `BUZZ_MULTI_COMMUNITY_RELAY` | `true` | Serve many communities by host; false serves only RELAY_URL's host. |
| `BUZZ_EPHEMERAL_TTL_OVERRIDE` | `not set` | Force every ephemeral channel to this TTL in seconds (testing). |
| `BUZZ_LIVE_MENTIONS_ENABLED` | `false` | Serve live mention subscriptions across readable channels (exactly true). |

### Huddles (LiveKit)

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_LIVEKIT_URL` | `not set` | Client-facing LiveKit WebSocket origin; huddles are off when unset. |
| `BUZZ_LIVEKIT_API_URL` | `not set` | LiveKit server API origin; defaults to BUZZ_LIVEKIT_URL over HTTP(S). |
| `BUZZ_LIVEKIT_API_KEY` | secret | LiveKit API key; required with BUZZ_LIVEKIT_URL. |
| `BUZZ_LIVEKIT_API_SECRET` | secret | LiveKit API secret; required with BUZZ_LIVEKIT_URL. |
| `BUZZ_LIVEKIT_ROOM_PREFIX` | `buzz` | Room name prefix; give each relay installation sharing LiveKit its own. |
| `BUZZ_LIVEKIT_LEASE_SECONDS` | `120` | Seconds a huddle seat lasts without renewal, 1 to 120. |
| `BUZZ_LIVEKIT_SWEEP_SECONDS` | `30` | Seconds between sweeps that remove unauthorized participants, 1 to 30. |

### Database and Redis

| Env var | Default | Description |
| --- | --- | --- |
| `DATABASE_URL` | secret | Primary PostgreSQL URL. |
| `READ_DATABASE_URL` | secret | Read-replica PostgreSQL URL. |
| `BUZZ_REPLICA_HEAD_MAX_AGE_SECS` | `not set` | Renamed to BUZZ_REPLICA_READ_MAX_AGE_MS; setting it fails startup. |
| `BUZZ_REPLICA_READ_MAX_AGE_MS` | `0` | Maximum replica lag in ms for replica reads; 0 is off. |
| `BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS` | `0` | Replica fence heartbeat in ms; 0 uses the built-in interval. |
| `REDIS_URL` | secret | Redis URL. |
| `BUZZ_DB_POOL_SIZE` | `50` | Primary pool size. |
| `BUZZ_DB_READ_POOL_SIZE` | `not set` | Replica pool size; defaults to the primary pool size. |
| `BUZZ_DB_PRIMARY_SEARCH_POOL_SIZE` | `not set` | Primary pool reserved for search reads. |
| `BUZZ_DB_READ_POOL_MIN` | `not set` | Minimum idle replica connections. |
| `BUZZ_DB_MAX_LIFETIME_SECS` | `not set` | Maximum connection lifetime in seconds. |
| `BUZZ_DB_MAX_LIFETIME_JITTER_SECS` | `not set` | Random spread added to the connection lifetime. |
| `BUZZ_PARTITION_AUDIT_INTERVAL_SECS` | `900` | Partition audit interval in seconds, clamped to 60..=86400. |
| `BUZZ_PARTITION_MANAGER_CREATE_ENABLED` | `true` | Create future event partitions. |
| `BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED` | `true` | Replace the catch-all partition with monthly ones. |
| `BUZZ_USER_MENTIONS_INDEX` | `false` | Run the per-user mentions index worker; turn on one release after the table ships. |
| `BUZZ_DB_LOCK_TIMEOUT_MS` | `not set` | Postgres lock_timeout; 0 disables; invalid keeps the default. |
| `BUZZ_DB_IDLE_TXN_TIMEOUT_MS` | `not set` | Postgres idle_in_transaction_session_timeout; 0 disables. |
| `BUZZ_DB_STATEMENT_TIMEOUT_MS` | `not set` | Postgres statement_timeout, clamped at connect. |

### Access

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_MAX_COMMUNITIES_PER_OWNER` | `50` | Active communities one owner may hold. |
| `BUZZ_REQUIRE_AUTH_TOKEN` | `false` | Require a token on REST requests. |
| `BUZZ_PUBKEY_ALLOWLIST` | `false` | Only allowlisted pubkeys may connect. |
| `BUZZ_REQUIRE_RELAY_MEMBERSHIP` | `false` | Only relay members may connect. |
| `BUZZ_ALLOW_NIP_OA_AUTH` | `false` | Accept NIP-OA owner attestations for agent auth. |
| `BUZZ_AGENT_BINDINGS` | `false` | Accept new active agent role grants; retirements are always accepted. |
| `BUZZ_WORKFLOW_ALLOW_HTTP_WEBHOOKS` | `false` | Allow plain-HTTP workflow webhooks. |
| `BUZZ_AGE_ATTESTATION_REQUIRED` | `false` | Require an age attestation to join. |
| `BUZZ_MEDIA_READ_MODE` | `off` | Media read authorization mode. |
| `BUZZ_GROUPS_ENABLED` | `true` | Enable groups. |
| `BUZZ_MENTIONABLE_GROUPS` | `false` | Let messages mention mentionable groups. Turn on only after a Stable desktop with group mentions has shipped: an older Stable desktop's Retry can resend a group mention under a stale label. |
| `BUZZ_AUDIT_ENABLED` | `true` | Write the audit log. |
| `BUZZ_WORKFLOW_AGENT_MENTIONS` | `any` | Which agents a workflow may mention. |

### Mesh

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_MESH` | `false` | Join the relay mesh (on, true or 1). |
| `BUZZ_MESH_BIND_ADDR` | `0.0.0.0:3478` | Mesh UDP listen address. |
| `BUZZ_MESH_DEMO_ECHO` | `false` | Echo mesh demo traffic. |
| `BUZZ_MESH_ADVERTISE_ADDR` | `not set` | Address peers dial; else POD_IP with the bound port. |
| `POD_IP` | `not set` | Pod IP (Kubernetes Downward API), for the mesh advertise address. |

### Operators

| Env var | Default | Description |
| --- | --- | --- |
| `RELAY_OWNER_PUBKEY` | `not set` | Relay owner's hex pubkey. |
| `RELAY_OPERATOR_API_ORIGIN` | `not set` | Canonical origin of the operator provisioning API. |
| `RELAY_OPERATOR_PUBKEYS` | `not set` | Comma-separated operator hex pubkeys. |
| `BUZZ_OPERATOR_LISTENERS` | `not set` | Semicolon-separated pubkey:delivery_url operator listeners. |
| `BUZZ_OPERATOR_LISTENER_TIMEOUT_MS` | `5000` | Operator listener delivery timeout in ms (100..=10000). |
| `BUZZ_STORAGE_USAGE_URL` | `not set` | Where storage usage reports are delivered. |

### Search

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_OPENSEARCH_URL` | `not set` | OpenSearch URL; unset turns OpenSearch off. |
| `BUZZ_OPENSEARCH_USERNAME` | `not set` | OpenSearch basic-auth user. |
| `BUZZ_OPENSEARCH_PASSWORD` | secret | OpenSearch basic-auth password. |
| `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE` | `not set` | Sign OpenSearch requests with AWS SigV4 for this service: es (Amazon OpenSearch Service). Serverless (aoss) is not supported. |
| `BUZZ_OPENSEARCH_AWS_REGION` | `not set` | SigV4 region; defaults to AWS_REGION, then AWS_DEFAULT_REGION. |
| `BUZZ_OPENSEARCH_INDEX_SHARDS` | `not set` | Primary shards of each new index; unset takes the cluster's default. |
| `BUZZ_OPENSEARCH_INDEX_REPLICAS` | `not set` | Replicas of each new index; unset takes the cluster's default. |
| `BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL` | `not set` | Refresh interval of each new index (positive, default 30s). |
| `AWS_REGION` | `not set` | AWS region, the fallback for SigV4 and S3. |
| `AWS_DEFAULT_REGION` | `not set` | AWS region used when AWS_REGION is blank. |
| `BUZZ_SEARCH_INDEXER_WORKERS` | `1` | OpenSearch indexer workers, 1 to 32, each holding a connection from the indexer's own pool (workers + 2). |
| `BUZZ_SEARCH_INDEXER_BATCH_SIZE` | `2000` | Outbox rows claimed per OpenSearch indexer batch, 1 to 10000 (default 2000). |

### Media

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_S3_ENDPOINT` | `http://localhost:9000` | S3 endpoint. |
| `BUZZ_S3_ACCESS_KEY` | secret | S3 access key. |
| `BUZZ_S3_SECRET_KEY` | secret | S3 secret key. |
| `BUZZ_S3_BUCKET` | `buzz-media` | S3 bucket. |
| `BUZZ_S3_REGION` | `not set` | S3 region; defaults to AWS_REGION, then us-east-1. |
| `BUZZ_S3_ADDRESSING_STYLE` | `path` | S3 addressing: path or virtual. |
| `BUZZ_MAX_IMAGE_BYTES` | `52428800` | Maximum image upload size. |
| `BUZZ_MAX_GIF_BYTES` | `10485760` | Maximum GIF upload size. |
| `BUZZ_MAX_VIDEO_BYTES` | `524288000` | Maximum video upload size. |
| `BUZZ_MAX_VIDEO_DURATION_SECS` | `1800` | Maximum video duration in seconds. |
| `BUZZ_MAX_FILE_BYTES` | `104857600` | Maximum file upload size. |
| `BUZZ_MEDIA_BASE_URL` | `http://localhost:3000/media` | Public base URL for media. |
| `BUZZ_MEDIA_UPLOAD_RECORDS` | `false` | Record each upload for moderation. |
| `BUZZ_MEDIA_UPLOAD_IP_HEADER` | `not set` | Header carrying the uploader's IP. |
| `BUZZ_MEDIA_UPLOAD_PORT_HEADER` | `not set` | Header carrying the uploader's port. |
| `BUZZ_MEDIA_MAX_CONCURRENT_UPLOADS` | `8` | Concurrent uploads across the relay. |
| `BUZZ_MEDIA_MAX_CONCURRENT_UPLOADS_PER_PUBKEY` | `2` | Concurrent uploads per pubkey, at most the relay-wide limit. |
| `BUZZ_MEDIA_UPLOADS_PER_MINUTE` | `30` | Uploads per pubkey per minute. |

### Git

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_GIT_REPO_PATH` | `./repos` | Directory for hosted repositories; created at startup. |
| `BUZZ_GIT_PACK_CACHE_PATH` | `not set` | Pack cache directory; defaults to <repo path>/.pack-cache. |
| `BUZZ_GIT_MAX_PACK_BYTES` | `524288000` | Maximum pushed pack size. |
| `BUZZ_GIT_MAX_REPO_BYTES` | `not set` | Maximum repository size; defaults to twice the pack limit. |
| `BUZZ_GIT_PACK_CACHE_MAX_BYTES` | `not set` | Pack cache size; defaults to five times the repo limit. |
| `BUZZ_GIT_PACK_CACHE_MAX_CONCURRENT_POPULATIONS` | `2` | Concurrent pack cache fills. |
| `BUZZ_GIT_MAX_REPOS_PER_PUBKEY` | `100` | Repositories per pubkey. |
| `BUZZ_GIT_MAX_CONCURRENT_OPS` | `20` | Concurrent git operations. |
| `BUZZ_GIT_HOOK_HMAC_SECRET` | secret | Git hook HMAC secret, at least 32 characters; random when unset. |
| `BUZZ_GIT_LEGACY_ROOT_PROOFS` | `true` | Allow legacy repository-root proofs as a fallback in NIP-FI Enforce. Set false to require exact Git endpoint and method proofs. |
| `BUZZ_SERVE_GIT_WEB_GUI` | `false` | Serve the git web GUI. |

### Push notifications

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_PUSH_ENABLED` | `false` | Send push notifications; needs BUZZ_PUSH_GATEWAY_DELIVERY_URL. |
| `BUZZ_PUSH_SKIP_AGENTS_ONLY_ENABLED` | `false` | Skip pushes for agents-only messages unless they tag the reader; agents-only thread titles always (exactly true). Applies only to NIP-PL v2 leases that set skip_aware. |
| `BUZZ_PUSH_LEASE_V2_ADVERTISED` | `false` | Set to exactly true to list buzz-push-lease-v2 in NIP-11. Keep off until every node behind the origin accepts NIP-PL lease v2. This token only signals lease support. Clients must check buzz-v1-push-eligible separately for signed preview lookups. Disable advertisement before rollback. |
| `BUZZ_PUSH_EXECUTOR_KEY_ID` | `relay-v1` | Key id the relay signs push deliveries with (1..=64 bytes). |
| `BUZZ_PUSH_GATEWAY_DELIVERY_URL` | `not set` | Push gateway /v1/deliveries URL; validated against BUZZ_PUSH_ENABLED. |
| `BUZZ_PUSH_GATEWAY_TIMEOUT_MS` | `2000` | Push gateway timeout in ms. |

### Join policy

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_TERMS_OF_SERVICE_MARKDOWN` | `not set` | Terms of service shown at join (Markdown, at most 256 KiB). |
| `BUZZ_PRIVACY_POLICY_MARKDOWN` | `not set` | Privacy policy shown at join (Markdown, at most 256 KiB). |
| `BUZZ_INVITE_V1_INVALID_AFTER` | `not set` | UTC RFC 3339 time after which v1 invites stop working. |

### Admin and web UI

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_ADMIN_HOST` | `not set` | Authority the admin dashboard and API answer on; unset turns them off. |
| `BUZZ_ADMIN_AUTH` | `not set` | Admin API auth: nip98 (default) or disabled. |
| `BUZZ_ADMIN_TOKEN` | secret | Removed; setting it logs a warning. |
| `BUZZ_ADMIN_WEB_DIR` | `not set` | Serve the admin UI from this directory (must hold index.html). |
| `BUZZ_WEB_DIR` | `not set` | Serve the web UI from this directory (must hold index.html). |
| `BUZZ_KLIPY_API_KEY` | secret | Klipy GIF search API key; unset turns GIF search off. |

### Buzz v1

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_V1_ENABLED` | `false` | Serve the Buzz v1 protocol (exactly true). |
| `BUZZ_V1_RETENTION_SECONDS` | `not set` | Personal read retention in seconds; read only when v1 is enabled. |
| `BUZZ_V1_READ_STATE_SIGNAL_ENABLED` | `false` | Send and advertise the Buzz v1 read-state signal (exactly true); needs v1 enabled. |
| `BUZZ_MEMBERSHIP_SNAPSHOT_ENABLED` | `false` | Publish membership snapshots (exactly true). |
| `BUZZ_MEMBERSHIP_PUBLIC_ENABLED` | `false` | Make membership public (exactly true). |

### Feature flag provider

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_FEATURE_FLAGS_PROVIDER` | `not set` | Live-setting provider: static (default) or launchdarkly. |
| `BUZZ_LAUNCHDARKLY_SDK_KEY` | secret | LaunchDarkly server SDK key; required for launchdarkly. |
| `BUZZ_LAUNCHDARKLY_RELAY_PROXY_URL` | `not set` | LaunchDarkly Relay Proxy URL. |

### Identity federation (NIP-FI)

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_NIP_FI_MODE` | `not set` | off, shadow or enforce (default off). |
| `BUZZ_NIP_FI_ENFORCE_PERCENT` | `not set` | Share of communities enforced, 0..=100 (default 100). |
| `BUZZ_NIP_FI_COMMUNITY_SOURCE` | `not set` | env or database (default env). |
| `BUZZ_NIP_FI_COMMUNITIES` | `not set` | JSON array of communities and their authorized issuers. |
| `BUZZ_NIP_FI_ISSUERS` | `not set` | JSON array of issuer configs; required when admission evaluates. |
| `BUZZ_NIP_FI_PROVISION_BINDING` | `not set` | JSON provisioning binding policy; must not cover a BUZZ_NIP_FI_COMMUNITIES host. |
| `BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS` | `not set` | Longest a federated connection lives. |
| `BUZZ_NIP_FI_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER` | `not set` | Disconnect records kept per issuer, 1..=10,000,000. |
| `BUZZ_NIP_FI_RESOLVER_NEGATIVE_CACHE_MAX` | `not set` | Cached host misses, 1..=1,000,000 (default 100,000). |
| `BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT` | `not set` | Concurrent host lookups, kept below BUZZ_DB_POOL_SIZE (default 8). |
| `BUZZ_NIP_FI_SNAPSHOT_MAX_ROWS` | `not set` | Community-issuer pairs in the resolver snapshot, at most 10,000,000. |
| `BUZZ_NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS` | `not set` | Resolver snapshot refresh timeout, shorter than the refresh interval. |
| `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS` | `false` | Accept issuer disconnects in shadow; needs BUZZ_NIP_FI_MODE=enforce. |
| `BUZZ_NIP_FI_CHANGES` | `false` | Serve the NIP-FI change feed. |

### Process

| Env var | Default | Description |
| --- | --- | --- |
| `BUZZ_AUTO_MIGRATE` | `false` | Run database migrations at startup. |
| `BUZZ_AUTOMATIC_BACKFILLS` | `false` | Run registered data backfills automatically (docs/data-backfills.md). |
| `BUZZ_EXAMPLE_BACKFILL` | `false` | Register the read-only example backfill (docs/data-backfills.md). |
| `BUZZ_GIT_RELAY_TRACE` | `not set` | New JSONL file for Git authorization traces in builds with the git-auth-trace feature. Unset or empty disables tracing. |
| `BUZZ_GIT_CONFORMANCE_PROBE` | `true` | Run the git storage conformance probe before the mesh boots. |
| `BUZZ_GIT_PROBE_WRITERS` | `32` | Concurrent writers in the git probe race. |
| `BUZZ_GIT_PROBE_ROUNDS` | `3` | Rounds in the git probe race. |
| `BUZZ_RECONCILE_CHANNELS` | `false` | Reconcile every channel at startup (dev and CI). |
| `BUZZ_REAPER_INTERVAL_SECS` | `60` | Ephemeral channel reaper interval. |
| `SPROUT_REMINDER_SCHEDULER_INTERVAL_SECS` | `10` | Reminder scheduler interval. |
| `SPROUT_REMINDER_SCHEDULER_BATCH_LIMIT` | `100` | Reminders released per scheduler pass. |
| `SPROUT_MAX_NOT_BEFORE_DELTA` | `31536000` | Furthest ahead a reminder may be scheduled, in seconds; advertised in NIP-11. |
| `BUZZ_COMMUNITY_REVALIDATE_INTERVAL_SECS` | `30` | Community revalidation interval. |
| `BUZZ_POOL_METRICS_INTERVAL_SECS` | `10` | Database pool metrics interval. |
| `BUZZ_USAGE_METRICS_INTERVAL_SECS` | `300` | Usage metrics interval. |
| `BUZZ_USAGE_METRICS_IDLE_TIMEOUT_SECS` | `not set` | Usage metrics idle timeout; defaults from the interval. |
| `BUZZ_DISCOVERY_REPAIR_LOOKBACK_HOURS` | `72` | Missing channel discovery repair lookback at startup; 0 disables. |
| `BUZZ_STORAGE_METRICS` | `snapshot` | Storage metrics reader: on unless off. |
| `RUST_LOG` | `not set` | Log filter. |
| `BUZZ_OTEL_FILTER` | `not set` | Trace export filter. |
| `OTEL_SERVICE_NAME` | `not set` | Trace service name (default buzz-relay). |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | `not set` | OTLP endpoint; trace export is on when set. |

## Retired

Setting one logs a warning.

- `BUZZ_RATE_LIMIT_AGENT_STANDARD_API_CALLS_PER_MIN`: agent API calls are not rate limited
- `BUZZ_REQUIRE_MEDIA_GET_AUTH`: GET/HEAD /media/* always require Blossom t=get auth plus relay membership; a value of `false` does not re-open unauthenticated media reads
- `BUZZ_REQUIRE_MEDIA_READ_AUTH`: GET/HEAD /media/* always require Blossom t=get auth plus relay membership; a value of `false` does not re-open unauthenticated media reads
- `BUZZ_NIP_FI_MAXIMUM_ASSERTION_AGE_SECS`: set `maximum_assertion_age_seconds` on each issuer in BUZZ_NIP_FI_ISSUERS instead
- `BUZZ_HUDDLE_AUDIO_AVAILABLE`: huddles run on LiveKit; set BUZZ_LIVEKIT_URL to enable them
