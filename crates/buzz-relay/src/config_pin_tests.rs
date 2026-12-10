//! Pins exactly what `Config::from_env` loads, field by field, so moving every
//! env var into declared settings cannot silently change a default or parser.
//!
//! Values are rendered by hand, never through a top-level `Debug`, so turning a
//! secret into a redacting type changes one accessor here, not an expected
//! value. Nested types without secrets whose type the move does not touch use
//! their own `Debug`.

use super::*;

/// Every env var `Config::from_env` reads. Each scenario starts from all of
/// them unset.
const CONFIG_VARS: &[&str] = &[
    "AWS_DEFAULT_REGION",
    "AWS_REGION",
    "BUZZ_ADMIN_AUTH",
    "BUZZ_ADMIN_HOST",
    "BUZZ_ADMIN_TOKEN",
    "BUZZ_ADMIN_WEB_DIR",
    "BUZZ_AGE_ATTESTATION_REQUIRED",
    "BUZZ_ALLOW_NIP_OA_AUTH",
    "BUZZ_AUDIT_ENABLED",
    "BUZZ_BIND_ADDR",
    "BUZZ_CLIENT_IP_HEADER",
    "BUZZ_CORS_ORIGINS",
    "BUZZ_DB_MAX_LIFETIME_JITTER_SECS",
    "BUZZ_DB_MAX_LIFETIME_SECS",
    "BUZZ_DB_POOL_SIZE",
    "BUZZ_DB_PRIMARY_SEARCH_POOL_SIZE",
    "BUZZ_DB_READ_POOL_MIN",
    "BUZZ_DB_READ_POOL_SIZE",
    "BUZZ_DRAIN_JITTER_MS",
    "BUZZ_EPHEMERAL_TTL_OVERRIDE",
    "BUZZ_GIT_HOOK_HMAC_SECRET",
    "BUZZ_GIT_MAX_CONCURRENT_OPS",
    "BUZZ_GIT_MAX_PACK_BYTES",
    "BUZZ_GIT_MAX_REPOS_PER_PUBKEY",
    "BUZZ_GIT_MAX_REPO_BYTES",
    "BUZZ_GIT_PACK_CACHE_MAX_BYTES",
    "BUZZ_GIT_PACK_CACHE_MAX_CONCURRENT_POPULATIONS",
    "BUZZ_GIT_PACK_CACHE_PATH",
    "BUZZ_GIT_REPO_PATH",
    "BUZZ_GROUPS_ENABLED",
    "BUZZ_HEALTH_PORT",
    "BUZZ_HUDDLE_AUDIO_AVAILABLE",
    "BUZZ_INVITE_V1_INVALID_AFTER",
    "BUZZ_KLIPY_API_KEY",
    "BUZZ_MAX_CONCURRENT_HANDLERS",
    "BUZZ_MAX_CONNECTIONS",
    "BUZZ_MAX_FILE_BYTES",
    "BUZZ_MAX_FRAME_BYTES",
    "BUZZ_MAX_GIF_BYTES",
    "BUZZ_MAX_IMAGE_BYTES",
    "BUZZ_MAX_VIDEO_BYTES",
    "BUZZ_MAX_VIDEO_DURATION_SECS",
    "BUZZ_MEDIA_BASE_URL",
    "BUZZ_MEDIA_MAX_CONCURRENT_UPLOADS",
    "BUZZ_MEDIA_MAX_CONCURRENT_UPLOADS_PER_PUBKEY",
    "BUZZ_MEDIA_READ_MODE",
    "BUZZ_MEDIA_UPLOADS_PER_MINUTE",
    "BUZZ_MEDIA_UPLOAD_IP_HEADER",
    "BUZZ_MEDIA_UPLOAD_PORT_HEADER",
    "BUZZ_MEDIA_UPLOAD_RECORDS",
    "BUZZ_MEMBERSHIP_PUBLIC_ENABLED",
    "BUZZ_LIVE_MENTIONS_ENABLED",
    "BUZZ_MEMBERSHIP_SNAPSHOT_ENABLED",
    "BUZZ_MESH",
    "BUZZ_MESH_BIND_ADDR",
    "BUZZ_MESH_DEMO_ECHO",
    "BUZZ_METRICS_PORT",
    "BUZZ_MULTI_COMMUNITY_RELAY",
    "BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS",
    "BUZZ_NIP_FI_CHANGES",
    "BUZZ_NIP_FI_COMMUNITIES",
    "BUZZ_NIP_FI_COMMUNITY_SOURCE",
    "BUZZ_NIP_FI_ENFORCE_PERCENT",
    "BUZZ_NIP_FI_ISSUERS",
    "BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS",
    "BUZZ_NIP_FI_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER",
    "BUZZ_NIP_FI_MODE",
    "BUZZ_NIP_FI_PROVISION_BINDING",
    "BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT",
    "BUZZ_NIP_FI_RESOLVER_NEGATIVE_CACHE_MAX",
    "BUZZ_NIP_FI_SNAPSHOT_MAX_ROWS",
    "BUZZ_NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS",
    "BUZZ_OPENSEARCH_AWS_REGION",
    "BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE",
    "BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL",
    "BUZZ_OPENSEARCH_INDEX_REPLICAS",
    "BUZZ_OPENSEARCH_INDEX_SHARDS",
    "BUZZ_OPENSEARCH_PASSWORD",
    "BUZZ_OPENSEARCH_URL",
    "BUZZ_OPENSEARCH_USERNAME",
    "BUZZ_OPERATOR_LISTENERS",
    "BUZZ_OPERATOR_LISTENER_TIMEOUT_MS",
    "BUZZ_PAIRING_RELAY_URL",
    "BUZZ_PARTITION_AUDIT_INTERVAL_SECS",
    "BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED",
    "BUZZ_PARTITION_MANAGER_CREATE_ENABLED",
    "BUZZ_PRIVACY_POLICY_MARKDOWN",
    "BUZZ_PUBKEY_ALLOWLIST",
    "BUZZ_PUSH_ENABLED",
    "BUZZ_PUSH_EXECUTOR_KEY_ID",
    "BUZZ_PUSH_GATEWAY_DELIVERY_URL",
    "BUZZ_PUSH_GATEWAY_TIMEOUT_MS",
    "BUZZ_RATE_LIMIT_AGENT_ELEVATED_MESSAGES_PER_MIN",
    "BUZZ_RATE_LIMIT_AGENT_PLATFORM_MESSAGES_PER_MIN",
    "BUZZ_RATE_LIMIT_AGENT_STANDARD_API_CALLS_PER_MIN",
    "BUZZ_RATE_LIMIT_AGENT_STANDARD_MESSAGES_PER_MIN",
    "BUZZ_RATE_LIMIT_GIF_SEARCHES_PER_MIN",
    "BUZZ_RATE_LIMIT_HUMAN_API_CALLS_PER_MIN",
    "BUZZ_RATE_LIMIT_HUMAN_MESSAGES_PER_MIN",
    "BUZZ_RATE_LIMIT_HUMAN_WS_EVENTS_PER_SEC",
    "BUZZ_RELAY_PRIVATE_KEY",
    "BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS",
    "BUZZ_REPLICA_HEAD_MAX_AGE_SECS",
    "BUZZ_REPLICA_READ_MAX_AGE_MS",
    "BUZZ_REQUIRE_AUTH_TOKEN",
    "BUZZ_REQUIRE_MEDIA_GET_AUTH",
    "BUZZ_REQUIRE_MEDIA_READ_AUTH",
    "BUZZ_REQUIRE_RELAY_MEMBERSHIP",
    "BUZZ_S3_ACCESS_KEY",
    "BUZZ_S3_ADDRESSING_STYLE",
    "BUZZ_S3_BUCKET",
    "BUZZ_S3_ENDPOINT",
    "BUZZ_S3_REGION",
    "BUZZ_S3_SECRET_KEY",
    "BUZZ_SEARCH_INDEXER_WORKERS",
    "BUZZ_SEND_BUFFER",
    "BUZZ_SERVE_GIT_WEB_GUI",
    "BUZZ_SLOW_CLIENT_GRACE_LIMIT",
    "BUZZ_STORAGE_USAGE_URL",
    "BUZZ_TERMS_OF_SERVICE_MARKDOWN",
    "BUZZ_UDS_PATH",
    "BUZZ_V1_ENABLED",
    "BUZZ_V1_RETENTION_SECONDS",
    "BUZZ_WEBHOOK_GATEWAY_API",
    "BUZZ_WEB_DIR",
    "BUZZ_WORKFLOW_AGENT_MENTIONS",
    "BUZZ_WORKFLOW_ALLOW_HTTP_WEBHOOKS",
    "DATABASE_URL",
    "READ_DATABASE_URL",
    "REDIS_URL",
    "RELAY_OPERATOR_API_ORIGIN",
    "RELAY_OPERATOR_PUBKEYS",
    "RELAY_OWNER_PUBKEY",
    "RELAY_URL",
];

const PUBKEY_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PUBKEY_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HMAC_SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

/// Paths the scenarios point at: web bundles holding `index.html`, and git
/// directories `from_env` creates.
struct Dirs {
    root: tempfile::TempDir,
}

impl Dirs {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temp dir");
        for web in ["web", "admin-web"] {
            std::fs::create_dir_all(root.path().join(web)).unwrap();
            std::fs::write(root.path().join(web).join("index.html"), "<html></html>").unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> String {
        self.root.path().join(name).display().to_string()
    }

    /// Replace the temp root in a rendered value so expectations are stable.
    fn scrub(&self, value: String) -> String {
        value.replace(&self.root.path().display().to_string(), "$TMP")
    }
}

fn issuer(name: &str) -> serde_json::Value {
    serde_json::json!({
        "issuer": format!("https://{name}.test"),
        "command_audiences": ["https://relay.test"],
        "token_class": "nip-fi+jwt",
        "algorithms": ["ES256"],
        "skew_seconds": 30,
        "maximum_assertion_age_seconds": 3600,
        "jwks_uri": format!("https://{name}.test/.well-known/jwks.json"),
        "jwks_refresh_interval_seconds": 300,
        "jwks_hard_deadline_seconds": 3600,
        "maximum_command_age_seconds": 30,
        "authorized_principals": [format!("admin@{name}.test")]
    })
}

/// Every var set to a valid non-default value, including each value a
/// default would otherwise derive.
fn full_primary(dirs: &Dirs) -> Vec<(&'static str, String)> {
    let issuers = serde_json::json!([issuer("issuer"), issuer("issuer-b")]).to_string();
    let communities = serde_json::json!([{
        "canonical_uri": "https://a.relay.test",
        "authorized_issuers": ["https://issuer.test", "https://issuer-b.test"],
    }])
    .to_string();
    let binding = serde_json::json!({
        "host_suffix": "provisioned.test",
        "authorized_issuers": ["https://issuer.test"],
    })
    .to_string();
    let s = |v: &str| v.to_string();
    vec![
        ("BUZZ_ADMIN_AUTH", s("disabled")),
        ("BUZZ_ADMIN_HOST", s("Admin.Example.Test:8443")),
        ("BUZZ_ADMIN_TOKEN", s("ignored")),
        ("BUZZ_ADMIN_WEB_DIR", dirs.path("admin-web")),
        ("BUZZ_AGE_ATTESTATION_REQUIRED", s("true")),
        ("BUZZ_ALLOW_NIP_OA_AUTH", s("1")),
        ("BUZZ_AUDIT_ENABLED", s("off")),
        ("BUZZ_BIND_ADDR", s("127.0.0.1:4000")),
        ("BUZZ_CLIENT_IP_HEADER", s("X-Real-IP")),
        ("BUZZ_CORS_ORIGINS", s(" https://a.test, ,https://b.test")),
        ("BUZZ_DB_MAX_LIFETIME_JITTER_SECS", s("30")),
        ("BUZZ_DB_MAX_LIFETIME_SECS", s("600")),
        ("BUZZ_DB_POOL_SIZE", s("40")),
        ("BUZZ_DB_PRIMARY_SEARCH_POOL_SIZE", s(" 0 ")),
        ("BUZZ_DB_READ_POOL_MIN", s("3")),
        ("BUZZ_DB_READ_POOL_SIZE", s("12")),
        ("BUZZ_DRAIN_JITTER_MS", s("99999")),
        ("BUZZ_EPHEMERAL_TTL_OVERRIDE", s("120")),
        ("BUZZ_GIT_HOOK_HMAC_SECRET", s(HMAC_SECRET)),
        ("BUZZ_GIT_MAX_CONCURRENT_OPS", s("7")),
        ("BUZZ_GIT_MAX_PACK_BYTES", s("1000")),
        ("BUZZ_GIT_MAX_REPOS_PER_PUBKEY", s("9")),
        ("BUZZ_GIT_MAX_REPO_BYTES", s("3000")),
        ("BUZZ_GIT_PACK_CACHE_MAX_BYTES", s("7000")),
        ("BUZZ_GIT_PACK_CACHE_MAX_CONCURRENT_POPULATIONS", s("4")),
        ("BUZZ_GIT_PACK_CACHE_PATH", dirs.path("pack-cache")),
        ("BUZZ_GIT_REPO_PATH", dirs.path("repos")),
        ("BUZZ_GROUPS_ENABLED", s("false")),
        ("BUZZ_HEALTH_PORT", s("18080")),
        ("BUZZ_HUDDLE_AUDIO_AVAILABLE", s("0")),
        ("BUZZ_INVITE_V1_INVALID_AFTER", s("2027-01-15T00:00:00Z")),
        ("BUZZ_KLIPY_API_KEY", s(" klipy-key ")),
        ("BUZZ_MAX_CONCURRENT_HANDLERS", s("64")),
        ("BUZZ_MAX_CONNECTIONS", s("500")),
        ("BUZZ_MAX_FILE_BYTES", s("1001")),
        ("BUZZ_MAX_FRAME_BYTES", s("2048")),
        ("BUZZ_MAX_GIF_BYTES", s("1002")),
        ("BUZZ_MAX_IMAGE_BYTES", s("1003")),
        ("BUZZ_MAX_VIDEO_BYTES", s("1004")),
        ("BUZZ_MAX_VIDEO_DURATION_SECS", s("60")),
        ("BUZZ_MEDIA_BASE_URL", s("https://cdn.test/media")),
        ("BUZZ_MEDIA_MAX_CONCURRENT_UPLOADS", s("3")),
        ("BUZZ_MEDIA_MAX_CONCURRENT_UPLOADS_PER_PUBKEY", s("9")),
        ("BUZZ_MEDIA_READ_MODE", s("shadow")),
        ("BUZZ_MEDIA_UPLOADS_PER_MINUTE", s("11")),
        ("BUZZ_MEDIA_UPLOAD_IP_HEADER", s(" X-Up-IP ")),
        ("BUZZ_MEDIA_UPLOAD_PORT_HEADER", s("X-Up-Port")),
        ("BUZZ_MEDIA_UPLOAD_RECORDS", s("true")),
        ("BUZZ_MEMBERSHIP_PUBLIC_ENABLED", s("true")),
        ("BUZZ_LIVE_MENTIONS_ENABLED", s("true")),
        ("BUZZ_MEMBERSHIP_SNAPSHOT_ENABLED", s("true")),
        ("BUZZ_MESH", s("ON")),
        ("BUZZ_MESH_BIND_ADDR", s("127.0.0.1:4478")),
        ("BUZZ_MESH_DEMO_ECHO", s("1")),
        ("BUZZ_METRICS_PORT", s("19102")),
        ("BUZZ_MULTI_COMMUNITY_RELAY", s("false")),
        ("BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS", s("true")),
        ("BUZZ_NIP_FI_CHANGES", s("on")),
        ("BUZZ_NIP_FI_COMMUNITIES", communities),
        ("BUZZ_NIP_FI_ENFORCE_PERCENT", s("40")),
        ("BUZZ_NIP_FI_ISSUERS", issuers),
        ("BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS", s("3600")),
        (
            "BUZZ_NIP_FI_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER",
            s("77"),
        ),
        ("BUZZ_NIP_FI_MODE", s("enforce")),
        ("BUZZ_NIP_FI_PROVISION_BINDING", binding),
        ("BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT", s("5")),
        ("BUZZ_NIP_FI_RESOLVER_NEGATIVE_CACHE_MAX", s("123")),
        ("BUZZ_NIP_FI_SNAPSHOT_MAX_ROWS", s("456")),
        ("BUZZ_NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS", s("789")),
        ("BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL", s("5s")),
        ("BUZZ_OPENSEARCH_INDEX_REPLICAS", s("1")),
        ("BUZZ_OPENSEARCH_INDEX_SHARDS", s("3")),
        ("BUZZ_OPENSEARCH_PASSWORD", s("os-pass")),
        ("BUZZ_OPENSEARCH_URL", s("https://search.test:9200")),
        ("BUZZ_OPENSEARCH_USERNAME", s("os-user")),
        (
            "BUZZ_OPERATOR_LISTENERS",
            format!("{PUBKEY_A}:https://listen.test/hook"),
        ),
        ("BUZZ_OPERATOR_LISTENER_TIMEOUT_MS", s("1500")),
        ("BUZZ_PAIRING_RELAY_URL", s(" wss://pair.test ")),
        ("BUZZ_PARTITION_AUDIT_INTERVAL_SECS", s("30")),
        ("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED", s("false")),
        ("BUZZ_PARTITION_MANAGER_CREATE_ENABLED", s("false")),
        ("BUZZ_PRIVACY_POLICY_MARKDOWN", s(" # Privacy ")),
        ("BUZZ_PUBKEY_ALLOWLIST", s("true")),
        ("BUZZ_PUSH_ENABLED", s("true")),
        ("BUZZ_PUSH_EXECUTOR_KEY_ID", s("relay-v9")),
        (
            "BUZZ_PUSH_GATEWAY_DELIVERY_URL",
            s("https://push.test/v1/deliveries"),
        ),
        ("BUZZ_PUSH_GATEWAY_TIMEOUT_MS", s("250")),
        ("BUZZ_RATE_LIMIT_AGENT_ELEVATED_MESSAGES_PER_MIN", s("101")),
        ("BUZZ_RATE_LIMIT_AGENT_PLATFORM_MESSAGES_PER_MIN", s("102")),
        ("BUZZ_RATE_LIMIT_AGENT_STANDARD_API_CALLS_PER_MIN", s("103")),
        ("BUZZ_RATE_LIMIT_AGENT_STANDARD_MESSAGES_PER_MIN", s("104")),
        ("BUZZ_RATE_LIMIT_GIF_SEARCHES_PER_MIN", s("105")),
        ("BUZZ_RATE_LIMIT_HUMAN_API_CALLS_PER_MIN", s("106")),
        ("BUZZ_RATE_LIMIT_HUMAN_MESSAGES_PER_MIN", s("107")),
        ("BUZZ_RATE_LIMIT_HUMAN_WS_EVENTS_PER_SEC", s("108")),
        ("BUZZ_RELAY_PRIVATE_KEY", s(PUBKEY_B)),
        ("BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS", s("1000")),
        ("BUZZ_REPLICA_READ_MAX_AGE_MS", s("250")),
        ("BUZZ_REQUIRE_AUTH_TOKEN", s("1")),
        ("BUZZ_REQUIRE_MEDIA_GET_AUTH", s("false")),
        ("BUZZ_REQUIRE_RELAY_MEMBERSHIP", s("true")),
        ("BUZZ_S3_ACCESS_KEY", s("s3-access")),
        ("BUZZ_S3_ADDRESSING_STYLE", s("virtual")),
        ("BUZZ_S3_BUCKET", s("bucket-x")),
        ("BUZZ_S3_ENDPOINT", s("https://s3.test")),
        ("BUZZ_S3_REGION", s("eu-west-3")),
        ("BUZZ_S3_SECRET_KEY", s("s3-secret")),
        ("BUZZ_SEARCH_INDEXER_WORKERS", s("4")),
        ("BUZZ_SEND_BUFFER", s("77")),
        ("BUZZ_SERVE_GIT_WEB_GUI", s("1")),
        ("BUZZ_SLOW_CLIENT_GRACE_LIMIT", s("3")),
        (
            "BUZZ_STORAGE_USAGE_URL",
            s("https://usage.test/v1/storage-usage"),
        ),
        ("BUZZ_TERMS_OF_SERVICE_MARKDOWN", s("# Terms")),
        ("BUZZ_UDS_PATH", s(" /run/buzz.sock ")),
        ("BUZZ_V1_ENABLED", s("true")),
        ("BUZZ_V1_RETENTION_SECONDS", s("3600")),
        ("BUZZ_WEBHOOK_GATEWAY_API", s("https://hooks.test")),
        ("BUZZ_WEB_DIR", dirs.path("web")),
        ("BUZZ_WORKFLOW_AGENT_MENTIONS", s("owner")),
        ("BUZZ_WORKFLOW_ALLOW_HTTP_WEBHOOKS", s("true")),
        ("DATABASE_URL", s("postgres://u:p@db.test:5432/x")),
        (
            "READ_DATABASE_URL",
            s(" postgres://u:p@replica.test:5432/x "),
        ),
        ("REDIS_URL", s("redis://redis.test:6380")),
        ("RELAY_OPERATOR_API_ORIGIN", s("https://ops.test/")),
        (
            "RELAY_OPERATOR_PUBKEYS",
            format!("{PUBKEY_A}, {}", PUBKEY_B.to_uppercase()),
        ),
        ("RELAY_OWNER_PUBKEY", s(PUBKEY_A)),
        ("RELAY_URL", s("wss://relay.test")),
    ]
}

/// The paths `full_primary` cannot take: SigV4 instead of basic auth, the
/// `AWS_*` region fallbacks, the NIP-FI database source, and every derived
/// default with its own var unset.
fn full_alt(dirs: &Dirs) -> Vec<(&'static str, String)> {
    let s = |v: &str| v.to_string();
    vec![
        ("AWS_DEFAULT_REGION", s("ap-south-1")),
        ("AWS_REGION", s(" ")),
        ("BUZZ_ADMIN_HOST", s("[::1]:3000")),
        ("BUZZ_DB_POOL_SIZE", s("4")),
        ("BUZZ_GIT_MAX_PACK_BYTES", s("1000")),
        ("BUZZ_GIT_REPO_PATH", dirs.path("alt-repos")),
        ("BUZZ_MEDIA_MAX_CONCURRENT_UPLOADS", s("1")),
        ("BUZZ_NIP_FI_COMMUNITY_SOURCE", s("database")),
        (
            "BUZZ_NIP_FI_ISSUERS",
            serde_json::json!([issuer("issuer")]).to_string(),
        ),
        ("BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS", s("60")),
        ("BUZZ_NIP_FI_MODE", s("shadow")),
        (
            "BUZZ_NIP_FI_PROVISION_BINDING",
            serde_json::json!({
                "host_suffix": "provisioned.test",
                "authorized_issuers": ["https://issuer.test"],
            })
            .to_string(),
        ),
        ("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE", s("aoss")),
        ("BUZZ_OPENSEARCH_URL", s("https://search.test")),
        ("BUZZ_REQUIRE_MEDIA_READ_AUTH", s("true")),
        ("BUZZ_SEARCH_INDEXER_WORKERS", s("2")),
    ]
}

/// The explicit OpenSearch SigV4 region, which overrides the `AWS_*`
/// fallback `full_alt` exercises.
fn sigv4_explicit_region() -> Vec<(&'static str, String)> {
    vec![
        ("AWS_REGION", "eu-north-1".to_string()),
        ("BUZZ_OPENSEARCH_AWS_REGION", "us-west-2".to_string()),
        ("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE", "es".to_string()),
        ("BUZZ_OPENSEARCH_URL", "https://search.test".to_string()),
    ]
}

/// Run `from_env` with exactly `vars` set and every other config var unset,
/// restoring the previous environment afterwards.
fn load(vars: &[(&str, String)]) -> Result<Config, ConfigError> {
    let saved: Vec<_> = CONFIG_VARS
        .iter()
        .map(|name| (*name, std::env::var_os(name)))
        .collect();
    for name in CONFIG_VARS {
        std::env::remove_var(name);
    }
    for (name, value) in vars {
        assert!(
            CONFIG_VARS.contains(name),
            "{name} missing from CONFIG_VARS"
        );
        std::env::set_var(name, value);
    }
    let result = Config::from_env();
    for (name, value) in saved {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    result
}

fn opt<T: ToString>(value: &Option<T>) -> String {
    value.as_ref().map_or_else(
        || "None".to_string(),
        |v| format!("Some({})", v.to_string()),
    )
}

/// One rendered entry per `Config` field. The exhaustive destructure makes a
/// new field a compile error here until it is pinned.
fn pinned(config: &Config) -> Vec<(&'static str, String)> {
    let Config {
        bind_addr,
        database_url,
        read_database_url,
        replica_read_max_age_ms,
        replica_fence_probe_interval_ms,
        drain_jitter_ms,
        redis_url,
        db_pool_size,
        db_read_pool_size,
        db_primary_search_pool_size,
        db_read_pool_min,
        db_max_lifetime_secs,
        db_max_lifetime_jitter_secs,
        relay_url,
        pairing_relay_url,
        webhook_gateway_api,
        max_connections,
        max_concurrent_handlers,
        send_buffer_size,
        max_frame_bytes,
        slow_client_grace_limit,
        client_ip_header,
        auth,
        require_auth_token,
        buzz_v1_enabled,
        membership_snapshot_enabled,
        membership_public_enabled,
        live_mentions_enabled,
        buzz_v1_retention_seconds,
        cors_origins,
        relay_private_key,
        uds_path,
        health_port,
        metrics_port,
        partition_audit_interval,
        partition_manager_create_enabled,
        partition_manager_advance_enabled,
        pubkey_allowlist_enabled,
        require_relay_membership,
        huddle_audio_available,
        mesh,
        mesh_demo_echo,
        relay_owner_pubkey,
        relay_operator_api_origin,
        relay_operator_pubkeys,
        multi_community_relay,
        operator_listener_delivery_urls,
        storage_usage_delivery_url,
        opensearch,
        search_indexer_workers,
        allow_nip_oa_auth,
        klipy,
        media,
        media_read_mode,
        media_max_concurrent_uploads,
        media_max_concurrent_uploads_per_pubkey,
        media_uploads_per_minute,
        audit_enabled,
        groups_enabled,
        workflow_agent_mentions,
        workflow_allow_http_webhooks,
        ephemeral_ttl_override,
        git_repo_path,
        git_pack_cache_path,
        git_max_pack_bytes,
        git_max_repo_bytes,
        git_pack_cache_max_bytes,
        git_pack_cache_max_concurrent_populations,
        git_max_repos_per_pubkey,
        git_max_concurrent_ops,
        git_hook_hmac_secret,
        push_enabled,
        push_executor_key_id,
        push_gateway_delivery_url,
        push_gateway_timeout,
        operator_listener_timeout,
        join_policy,
        invite_v1_invalid_after,
        admin,
        web_dir,
        serve_git_web_gui,
        nip_fi,
        nip_fi_provision_binding,
        nip_fi_changes,
        nip_fi_resolver_bounds,
    } = config;
    let rl = &auth.rate_limits;
    let mut listeners: Vec<_> = operator_listener_delivery_urls
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    listeners.sort();
    let path = |p: &std::path::PathBuf| p.display().to_string();
    let hmac = if git_hook_hmac_secret == HMAC_SECRET {
        git_hook_hmac_secret.clone()
    } else if git_hook_hmac_secret.len() == 64
        && git_hook_hmac_secret
            .chars()
            .all(|c| matches!(c, '0'..='9' | 'a'..='f'))
    {
        "<random 64 hex>".to_string()
    } else {
        format!("<unexpected {}>", git_hook_hmac_secret.len())
    };
    vec![
        ("bind_addr", bind_addr.to_string()),
        ("database_url", database_url.clone()),
        ("read_database_url", opt(read_database_url)),
        (
            "replica_read_max_age_ms",
            replica_read_max_age_ms.to_string(),
        ),
        (
            "replica_fence_probe_interval_ms",
            replica_fence_probe_interval_ms.to_string(),
        ),
        ("drain_jitter_ms", drain_jitter_ms.to_string()),
        ("redis_url", redis_url.clone()),
        ("db_pool_size", db_pool_size.to_string()),
        ("db_read_pool_size", opt(db_read_pool_size)),
        (
            "db_primary_search_pool_size",
            opt(db_primary_search_pool_size),
        ),
        ("db_read_pool_min", opt(db_read_pool_min)),
        ("db_max_lifetime_secs", opt(db_max_lifetime_secs)),
        (
            "db_max_lifetime_jitter_secs",
            opt(db_max_lifetime_jitter_secs),
        ),
        ("relay_url", relay_url.clone()),
        ("pairing_relay_url", opt(pairing_relay_url)),
        ("webhook_gateway_api", opt(webhook_gateway_api)),
        ("max_connections", max_connections.to_string()),
        (
            "max_concurrent_handlers",
            max_concurrent_handlers.to_string(),
        ),
        ("send_buffer_size", send_buffer_size.to_string()),
        ("max_frame_bytes", max_frame_bytes.to_string()),
        (
            "slow_client_grace_limit",
            slow_client_grace_limit.to_string(),
        ),
        ("client_ip_header", opt(client_ip_header)),
        (
            "rate_limits.human_messages_per_min",
            rl.human_messages_per_min.to_string(),
        ),
        (
            "rate_limits.gif_searches_per_min",
            rl.gif_searches_per_min.to_string(),
        ),
        (
            "rate_limits.human_api_calls_per_min",
            rl.human_api_calls_per_min.to_string(),
        ),
        (
            "rate_limits.human_ws_events_per_sec",
            rl.human_ws_events_per_sec.to_string(),
        ),
        (
            "rate_limits.agent_standard_messages_per_min",
            rl.agent_standard_messages_per_min.to_string(),
        ),
        (
            "rate_limits.agent_standard_api_calls_per_min",
            rl.agent_standard_api_calls_per_min.to_string(),
        ),
        (
            "rate_limits.agent_elevated_messages_per_min",
            rl.agent_elevated_messages_per_min.to_string(),
        ),
        (
            "rate_limits.agent_platform_messages_per_min",
            rl.agent_platform_messages_per_min.to_string(),
        ),
        ("require_auth_token", require_auth_token.to_string()),
        ("buzz_v1_enabled", buzz_v1_enabled.to_string()),
        (
            "membership_snapshot_enabled",
            membership_snapshot_enabled.to_string(),
        ),
        (
            "membership_public_enabled",
            membership_public_enabled.to_string(),
        ),
        ("live_mentions_enabled", live_mentions_enabled.to_string()),
        (
            "buzz_v1_retention_seconds",
            buzz_v1_retention_seconds.to_string(),
        ),
        ("cors_origins", cors_origins.join(",")),
        ("relay_private_key", opt(relay_private_key)),
        ("uds_path", opt(uds_path)),
        ("health_port", health_port.to_string()),
        ("metrics_port", metrics_port.to_string()),
        (
            "partition_audit_interval_secs",
            partition_audit_interval.as_secs().to_string(),
        ),
        (
            "partition_manager_create_enabled",
            partition_manager_create_enabled.to_string(),
        ),
        (
            "partition_manager_advance_enabled",
            partition_manager_advance_enabled.to_string(),
        ),
        (
            "pubkey_allowlist_enabled",
            pubkey_allowlist_enabled.to_string(),
        ),
        (
            "require_relay_membership",
            require_relay_membership.to_string(),
        ),
        ("huddle_audio_available", huddle_audio_available.to_string()),
        ("mesh", format!("{mesh:?}")),
        ("mesh_demo_echo", mesh_demo_echo.to_string()),
        ("relay_owner_pubkey", opt(relay_owner_pubkey)),
        ("relay_operator_api_origin", opt(relay_operator_api_origin)),
        ("relay_operator_pubkeys", relay_operator_pubkeys.join(",")),
        ("multi_community_relay", multi_community_relay.to_string()),
        ("operator_listener_delivery_urls", listeners.join(",")),
        (
            "storage_usage_delivery_url",
            opt(storage_usage_delivery_url),
        ),
        (
            "opensearch",
            match opensearch {
                None => "None".to_string(),
                Some(os) => format!(
                    "url={} basic_auth={} aws_sigv4={} index_prefix={} index_settings={:?}",
                    os.url,
                    opt(&os.basic_auth.as_ref().map(|(u, p)| format!("{u}:{p}"))),
                    opt(&os
                        .aws_sigv4
                        .as_ref()
                        .map(|a| format!("{}@{}", a.service, a.region))),
                    os.index_prefix,
                    os.index_settings,
                ),
            },
        ),
        ("search_indexer_workers", search_indexer_workers.to_string()),
        ("allow_nip_oa_auth", allow_nip_oa_auth.to_string()),
        (
            "klipy",
            opt(&klipy.as_ref().map(|k| k.api_key().to_string())),
        ),
        ("media.s3_endpoint", media.s3_endpoint.clone()),
        ("media.s3_access_key", media.s3_access_key.clone()),
        ("media.s3_secret_key", media.s3_secret_key.clone()),
        ("media.s3_bucket", media.s3_bucket.clone()),
        ("media.s3_region", media.s3_region.clone()),
        (
            "media.s3_addressing_style",
            format!("{:?}", media.s3_addressing_style),
        ),
        ("media.max_image_bytes", media.max_image_bytes.to_string()),
        ("media.max_gif_bytes", media.max_gif_bytes.to_string()),
        ("media.max_video_bytes", media.max_video_bytes.to_string()),
        (
            "media.max_video_duration_secs",
            media.max_video_duration_secs.to_string(),
        ),
        ("media.max_file_bytes", media.max_file_bytes.to_string()),
        ("media.public_base_url", media.public_base_url.clone()),
        (
            "media.upload_records_enabled",
            media.upload_records_enabled.to_string(),
        ),
        ("media.upload_ip_header", opt(&media.upload_ip_header)),
        ("media.upload_port_header", opt(&media.upload_port_header)),
        ("media_read_mode", format!("{media_read_mode:?}")),
        (
            "media_max_concurrent_uploads",
            media_max_concurrent_uploads.to_string(),
        ),
        (
            "media_max_concurrent_uploads_per_pubkey",
            media_max_concurrent_uploads_per_pubkey.to_string(),
        ),
        (
            "media_uploads_per_minute",
            media_uploads_per_minute.to_string(),
        ),
        ("audit_enabled", audit_enabled.to_string()),
        ("groups_enabled", groups_enabled.to_string()),
        (
            "workflow_agent_mentions",
            format!("{workflow_agent_mentions:?}"),
        ),
        (
            "workflow_allow_http_webhooks",
            workflow_allow_http_webhooks.to_string(),
        ),
        ("ephemeral_ttl_override", opt(ephemeral_ttl_override)),
        ("git_repo_path", path(git_repo_path)),
        ("git_pack_cache_path", path(git_pack_cache_path)),
        ("git_max_pack_bytes", git_max_pack_bytes.to_string()),
        ("git_max_repo_bytes", git_max_repo_bytes.to_string()),
        (
            "git_pack_cache_max_bytes",
            git_pack_cache_max_bytes.to_string(),
        ),
        (
            "git_pack_cache_max_concurrent_populations",
            git_pack_cache_max_concurrent_populations.to_string(),
        ),
        (
            "git_max_repos_per_pubkey",
            git_max_repos_per_pubkey.to_string(),
        ),
        ("git_max_concurrent_ops", git_max_concurrent_ops.to_string()),
        ("git_hook_hmac_secret", hmac),
        ("push_enabled", push_enabled.to_string()),
        ("push_executor_key_id", push_executor_key_id.clone()),
        ("push_gateway_delivery_url", opt(push_gateway_delivery_url)),
        (
            "push_gateway_timeout_ms",
            push_gateway_timeout.as_millis().to_string(),
        ),
        (
            "operator_listener_timeout_ms",
            operator_listener_timeout.as_millis().to_string(),
        ),
        ("join_policy", format!("{join_policy:?}")),
        ("invite_v1_invalid_after", opt(invite_v1_invalid_after)),
        ("admin", format!("{admin:?}")),
        ("web_dir", opt(&web_dir.as_ref().map(path))),
        ("serve_git_web_gui", serve_git_web_gui.to_string()),
        ("nip_fi", format!("{nip_fi:?}")),
        (
            "nip_fi_provision_binding",
            format!("{nip_fi_provision_binding:?}"),
        ),
        ("nip_fi_changes", nip_fi_changes.to_string()),
        (
            "nip_fi_resolver_bounds",
            format!("{nip_fi_resolver_bounds:?}"),
        ),
    ]
}

/// Load `vars` and render the result with temp paths scrubbed.
fn render(dirs: &Dirs, vars: &[(&str, String)]) -> Vec<String> {
    let config = load(vars).unwrap_or_else(|e| panic!("scenario must load: {e}"));
    pinned(&config)
        .into_iter()
        .map(|(name, value)| dirs.scrub(format!("{name}={value}")))
        .collect()
}

fn check(scenario: &str, actual: Vec<String>, expected: &str) {
    let expected: Vec<String> = expected.lines().map(str::to_string).collect();
    if std::env::var_os("BUZZ_PRINT_CONFIG_PINS").is_some() {
        println!("--- {scenario}\n{}", actual.join("\n"));
    }
    assert_eq!(actual, expected, "{scenario}: Config::from_env changed");
}

#[test]
fn every_config_var_is_set_by_a_full_scenario() {
    let dirs = Dirs::new();
    let set: std::collections::BTreeSet<&str> = full_primary(&dirs)
        .into_iter()
        .chain(full_alt(&dirs))
        .chain(sigv4_explicit_region())
        .map(|(name, _)| name)
        .collect();
    let missing: Vec<_> = CONFIG_VARS
        .iter()
        .filter(|name| !set.contains(**name) && **name != "BUZZ_REPLICA_HEAD_MAX_AGE_SECS")
        .collect();
    assert!(missing.is_empty(), "no scenario sets {missing:?}");
}

#[test]
fn config_pins_empty_env() {
    let _guards = super::tests::env_guards();
    let dirs = Dirs::new();
    // The git repo default is relative to the working directory; point it at
    // the temp dir so the test creates nothing in the checkout.
    let vars = [("BUZZ_GIT_REPO_PATH", dirs.path("repos"))];
    check("empty", render(&dirs, &vars), EXPECTED_EMPTY);
}

#[test]
fn config_pins_full_primary_env() {
    let _guards = super::tests::env_guards();
    let dirs = Dirs::new();
    check(
        "full_primary",
        render(&dirs, &full_primary(&dirs)),
        EXPECTED_FULL_PRIMARY,
    );
}

#[test]
fn config_pins_full_alt_env() {
    let _guards = super::tests::env_guards();
    let dirs = Dirs::new();
    check(
        "full_alt",
        render(&dirs, &full_alt(&dirs)),
        EXPECTED_FULL_ALT,
    );
}

#[test]
fn config_pins_sigv4_explicit_region() {
    let _guards = super::tests::env_guards();
    let dirs = Dirs::new();
    let mut vars = sigv4_explicit_region();
    vars.push(("BUZZ_GIT_REPO_PATH", dirs.path("repos")));
    let opensearch: Vec<String> = render(&dirs, &vars)
        .into_iter()
        .filter(|line| line.starts_with("opensearch=") || line.starts_with("media.s3_region="))
        .collect();
    assert_eq!(
        opensearch,
        [
            "opensearch=url=https://search.test/ basic_auth=None aws_sigv4=Some(es@us-west-2) index_prefix=buzz- index_settings=IndexSettings { shards: None, replicas: None, refresh_interval: \"30s\" }",
            "media.s3_region=eu-north-1",
        ]
    );
}

#[test]
fn config_pins_startup_errors() {
    let _guards = super::tests::env_guards();
    let dirs = Dirs::new();
    let repo = ("BUZZ_GIT_REPO_PATH", dirs.path("repos"));
    for (name, value, message) in [
        (
            "BUZZ_REPLICA_HEAD_MAX_AGE_SECS",
            "5",
            "BUZZ_REPLICA_HEAD_MAX_AGE_SECS was renamed to BUZZ_REPLICA_READ_MAX_AGE_MS",
        ),
        (
            "BUZZ_AUDIT_ENABLED",
            "maybe",
            "BUZZ_AUDIT_ENABLED must be true or false",
        ),
        (
            "BUZZ_RATE_LIMIT_HUMAN_MESSAGES_PER_MIN",
            "0",
            "BUZZ_RATE_LIMIT_HUMAN_MESSAGES_PER_MIN must be a positive integer",
        ),
        ("BUZZ_MEDIA_READ_MODE", "loud", "BUZZ_MEDIA_READ_MODE"),
        (
            "RELAY_OPERATOR_API_ORIGIN",
            "https://ops.test/path",
            "RELAY_OPERATOR_API_ORIGIN must be an http(s) origin",
        ),
    ] {
        let error = load(&[repo.clone(), (name, value.to_string())])
            .err()
            .unwrap_or_else(|| panic!("{name}={value} must fail startup"));
        assert!(
            error.to_string().contains(message),
            "{name}={value}: {error}"
        );
    }
}

const EXPECTED_EMPTY: &str = r##"bind_addr=0.0.0.0:3000
database_url=postgres://buzz:buzz_dev@localhost:5432/buzz
read_database_url=None
replica_read_max_age_ms=0
replica_fence_probe_interval_ms=0
drain_jitter_ms=0
redis_url=redis://localhost:6379
db_pool_size=50
db_read_pool_size=None
db_primary_search_pool_size=None
db_read_pool_min=None
db_max_lifetime_secs=None
db_max_lifetime_jitter_secs=None
relay_url=ws://localhost:3000
pairing_relay_url=None
webhook_gateway_api=None
max_connections=10000
max_concurrent_handlers=1024
send_buffer_size=1000
max_frame_bytes=524288
slow_client_grace_limit=15
client_ip_header=None
rate_limits.human_messages_per_min=60
rate_limits.gif_searches_per_min=30
rate_limits.human_api_calls_per_min=300
rate_limits.human_ws_events_per_sec=10
rate_limits.agent_standard_messages_per_min=120
rate_limits.agent_standard_api_calls_per_min=600
rate_limits.agent_elevated_messages_per_min=300
rate_limits.agent_platform_messages_per_min=600
require_auth_token=false
buzz_v1_enabled=false
membership_snapshot_enabled=false
membership_public_enabled=false
live_mentions_enabled=false
buzz_v1_retention_seconds=2592000
cors_origins=
relay_private_key=None
uds_path=None
health_port=8080
metrics_port=9102
partition_audit_interval_secs=900
partition_manager_create_enabled=true
partition_manager_advance_enabled=true
pubkey_allowlist_enabled=false
require_relay_membership=false
huddle_audio_available=true
mesh=MeshConfig { enabled: false, bind_addr: 0.0.0.0:3478, registry_refresh: 15s }
mesh_demo_echo=false
relay_owner_pubkey=None
relay_operator_api_origin=None
relay_operator_pubkeys=
multi_community_relay=true
operator_listener_delivery_urls=
storage_usage_delivery_url=None
opensearch=None
search_indexer_workers=1
allow_nip_oa_auth=false
klipy=None
media.s3_endpoint=http://localhost:9000
media.s3_access_key=buzz_dev
media.s3_secret_key=buzz_dev_secret
media.s3_bucket=buzz-media
media.s3_region=us-east-1
media.s3_addressing_style=Path
media.max_image_bytes=52428800
media.max_gif_bytes=10485760
media.max_video_bytes=524288000
media.max_video_duration_secs=1800
media.max_file_bytes=104857600
media.public_base_url=http://localhost:3000/media
media.upload_records_enabled=false
media.upload_ip_header=None
media.upload_port_header=None
media_read_mode=Off
media_max_concurrent_uploads=8
media_max_concurrent_uploads_per_pubkey=2
media_uploads_per_minute=30
audit_enabled=true
groups_enabled=true
workflow_agent_mentions=Any
workflow_allow_http_webhooks=false
ephemeral_ttl_override=None
git_repo_path=$TMP/repos
git_pack_cache_path=$TMP/repos/.pack-cache
git_max_pack_bytes=524288000
git_max_repo_bytes=1048576000
git_pack_cache_max_bytes=5242880000
git_pack_cache_max_concurrent_populations=2
git_max_repos_per_pubkey=100
git_max_concurrent_ops=20
git_hook_hmac_secret=<random 64 hex>
push_enabled=false
push_executor_key_id=relay-v1
push_gateway_delivery_url=None
push_gateway_timeout_ms=2000
operator_listener_timeout_ms=5000
join_policy=None
invite_v1_invalid_after=None
admin=None
web_dir=None
serve_git_web_gui=false
nip_fi=NipFiRelayConfig { mode: Off, source: Env, registry: IssuerRegistry { policies: {} }, communities: NipFiCommunities { by_host: {}, any_host: None }, jwks_configs: [], max_connection_lifetime_secs: 0, command_configs: [], profile_policies: [], enforce_percent: 0, accept_shadow_disconnects: false, max_retained_disconnect_records_per_issuer: 50000 }
nip_fi_provision_binding=None
nip_fi_changes=false
nip_fi_resolver_bounds=ResolverBounds { negative_cache_max: 100000, max_inflight: 8, snapshot_max_rows: 1000000, refresh_timeout: 10s, max_pending_hosts: 1024, max_waiters: 4096, permit_wait: 50ms, lookup_timeout: 500ms }"##;
const EXPECTED_FULL_PRIMARY: &str = r##"bind_addr=127.0.0.1:4000
database_url=postgres://u:p@db.test:5432/x
read_database_url=Some(postgres://u:p@replica.test:5432/x)
replica_read_max_age_ms=250
replica_fence_probe_interval_ms=1000
drain_jitter_ms=20000
redis_url=redis://redis.test:6380
db_pool_size=40
db_read_pool_size=Some(12)
db_primary_search_pool_size=Some(0)
db_read_pool_min=Some(3)
db_max_lifetime_secs=Some(600)
db_max_lifetime_jitter_secs=Some(30)
relay_url=wss://relay.test
pairing_relay_url=Some(wss://pair.test)
webhook_gateway_api=Some(https://hooks.test)
max_connections=500
max_concurrent_handlers=64
send_buffer_size=77
max_frame_bytes=2048
slow_client_grace_limit=3
client_ip_header=Some(x-real-ip)
rate_limits.human_messages_per_min=107
rate_limits.gif_searches_per_min=105
rate_limits.human_api_calls_per_min=106
rate_limits.human_ws_events_per_sec=108
rate_limits.agent_standard_messages_per_min=104
rate_limits.agent_standard_api_calls_per_min=103
rate_limits.agent_elevated_messages_per_min=101
rate_limits.agent_platform_messages_per_min=102
require_auth_token=true
buzz_v1_enabled=true
membership_snapshot_enabled=true
membership_public_enabled=true
live_mentions_enabled=true
buzz_v1_retention_seconds=3600
cors_origins=https://a.test,https://b.test
relay_private_key=Some(bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb)
uds_path=Some(/run/buzz.sock)
health_port=18080
metrics_port=19102
partition_audit_interval_secs=60
partition_manager_create_enabled=false
partition_manager_advance_enabled=false
pubkey_allowlist_enabled=true
require_relay_membership=true
huddle_audio_available=false
mesh=MeshConfig { enabled: true, bind_addr: 127.0.0.1:4478, registry_refresh: 15s }
mesh_demo_echo=true
relay_owner_pubkey=Some(aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)
relay_operator_api_origin=Some(https://ops.test)
relay_operator_pubkeys=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa,bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
multi_community_relay=false
operator_listener_delivery_urls=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa=https://listen.test/hook
storage_usage_delivery_url=Some(https://usage.test/v1/storage-usage)
opensearch=url=https://search.test:9200/ basic_auth=Some(os-user:os-pass) aws_sigv4=None index_prefix=buzz- index_settings=IndexSettings { shards: Some(3), replicas: Some(1), refresh_interval: "5s" }
search_indexer_workers=4
allow_nip_oa_auth=true
klipy=Some(klipy-key)
media.s3_endpoint=https://s3.test
media.s3_access_key=s3-access
media.s3_secret_key=s3-secret
media.s3_bucket=bucket-x
media.s3_region=eu-west-3
media.s3_addressing_style=Virtual
media.max_image_bytes=1003
media.max_gif_bytes=1002
media.max_video_bytes=1004
media.max_video_duration_secs=60
media.max_file_bytes=1001
media.public_base_url=https://cdn.test/media
media.upload_records_enabled=true
media.upload_ip_header=Some(x-up-ip)
media.upload_port_header=Some(x-up-port)
media_read_mode=Shadow
media_max_concurrent_uploads=3
media_max_concurrent_uploads_per_pubkey=3
media_uploads_per_minute=11
audit_enabled=false
groups_enabled=false
workflow_agent_mentions=Owner
workflow_allow_http_webhooks=true
ephemeral_ttl_override=Some(120)
git_repo_path=$TMP/repos
git_pack_cache_path=$TMP/pack-cache
git_max_pack_bytes=1000
git_max_repo_bytes=3000
git_pack_cache_max_bytes=7000
git_pack_cache_max_concurrent_populations=4
git_max_repos_per_pubkey=9
git_max_concurrent_ops=7
git_hook_hmac_secret=0123456789abcdef0123456789abcdef0123456789abcdef
push_enabled=true
push_executor_key_id=relay-v9
push_gateway_delivery_url=Some(https://push.test/v1/deliveries)
push_gateway_timeout_ms=250
operator_listener_timeout_ms=1500
join_policy=Some(JoinPolicyConfig { terms_markdown: Some("# Terms"), privacy_markdown: Some("# Privacy"), age_attestation_required: true, version: "e7bd1e38682d340337b588faf3903921fe217da988bce8d8c9b6e25d00faf2ba" })
invite_v1_invalid_after=Some(1799971200)
admin=Some(AdminConfig { host: "admin.example.test:8443", auth: Disabled, web_dir: Some("$TMP/admin-web") })
web_dir=Some($TMP/web)
serve_git_web_gui=true
nip_fi=NipFiRelayConfig { mode: Enforce, source: Env, registry: IssuerRegistry { policies: {"https://issuer-b.test": IssuerPolicy { issuer: "https://issuer-b.test", command_audiences: ["https://relay.test"], token_class: DedicatedNipFi, freshness: OfflineJwt, algorithms: [ES256], skew_seconds: 30, maximum_assertion_age_seconds: 3600, maximum_status_age_seconds: None, jwks_source_contract: JwksSourceContract { jwks_uri: "https://issuer-b.test/.well-known/jwks.json", transport: PublicHttps, refresh_interval_seconds: 300, key_snapshot_hard_deadline_seconds: 3600 }, public_profile: false, public_issuer_label: None, id: AssertionPolicyId(7389da8c863ef7e83ed8bc3b5bde6f9bda2800fdc359c9d44508ee3b3ed7f9ae) }, "https://issuer.test": IssuerPolicy { issuer: "https://issuer.test", command_audiences: ["https://relay.test"], token_class: DedicatedNipFi, freshness: OfflineJwt, algorithms: [ES256], skew_seconds: 30, maximum_assertion_age_seconds: 3600, maximum_status_age_seconds: None, jwks_source_contract: JwksSourceContract { jwks_uri: "https://issuer.test/.well-known/jwks.json", transport: PublicHttps, refresh_interval_seconds: 300, key_snapshot_hard_deadline_seconds: 3600 }, public_profile: false, public_issuer_label: None, id: AssertionPolicyId(c38485c2f0455190a7ed50971b98ee510a5ec8acc8eaccc349a543430c2cf306) }} }, communities: NipFiCommunities { by_host: {"a.relay.test": CommunityBinding { expected_aud: "https://a.relay.test", authorized_issuers: {"https://issuer-b.test", "https://issuer.test"} }}, any_host: None }, jwks_configs: [IssuerJwksConfig { issuer: "https://issuer.test", contract: JwksSourceContract { jwks_uri: "https://issuer.test/.well-known/jwks.json", transport: PublicHttps, refresh_interval_seconds: 300, key_snapshot_hard_deadline_seconds: 3600 } }, IssuerJwksConfig { issuer: "https://issuer-b.test", contract: JwksSourceContract { jwks_uri: "https://issuer-b.test/.well-known/jwks.json", transport: PublicHttps, refresh_interval_seconds: 300, key_snapshot_hard_deadline_seconds: 3600 } }], max_connection_lifetime_secs: 3600, command_configs: [("https://issuer.test", CommandIssuerEnvConfig { maximum_command_age_seconds: Some(30), authorized_principals: Some(["admin@issuer.test"]), deny_set_capacity: None }), ("https://issuer-b.test", CommandIssuerEnvConfig { maximum_command_age_seconds: Some(30), authorized_principals: Some(["admin@issuer-b.test"]), deny_set_capacity: None })], profile_policies: [ProfilePolicy([REDACTED]), ProfilePolicy([REDACTED])], enforce_percent: 40, accept_shadow_disconnects: true, max_retained_disconnect_records_per_issuer: 77 }
nip_fi_provision_binding=Some(ProvisionBindingPolicy { host_suffix: "provisioned.test", authorized_issuers: ["https://issuer.test"], configured_issuers: {"https://issuer-b.test", "https://issuer.test"}, command_audiences: {"https://relay.test"} })
nip_fi_changes=true
nip_fi_resolver_bounds=ResolverBounds { negative_cache_max: 123, max_inflight: 5, snapshot_max_rows: 456, refresh_timeout: 789ms, max_pending_hosts: 1024, max_waiters: 4096, permit_wait: 50ms, lookup_timeout: 500ms }"##;
const EXPECTED_FULL_ALT: &str = r##"bind_addr=0.0.0.0:3000
database_url=postgres://buzz:buzz_dev@localhost:5432/buzz
read_database_url=None
replica_read_max_age_ms=0
replica_fence_probe_interval_ms=0
drain_jitter_ms=0
redis_url=redis://localhost:6379
db_pool_size=4
db_read_pool_size=None
db_primary_search_pool_size=None
db_read_pool_min=None
db_max_lifetime_secs=None
db_max_lifetime_jitter_secs=None
relay_url=ws://localhost:3000
pairing_relay_url=None
webhook_gateway_api=None
max_connections=10000
max_concurrent_handlers=1024
send_buffer_size=1000
max_frame_bytes=524288
slow_client_grace_limit=15
client_ip_header=None
rate_limits.human_messages_per_min=60
rate_limits.gif_searches_per_min=30
rate_limits.human_api_calls_per_min=300
rate_limits.human_ws_events_per_sec=10
rate_limits.agent_standard_messages_per_min=120
rate_limits.agent_standard_api_calls_per_min=600
rate_limits.agent_elevated_messages_per_min=300
rate_limits.agent_platform_messages_per_min=600
require_auth_token=false
buzz_v1_enabled=false
membership_snapshot_enabled=false
membership_public_enabled=false
live_mentions_enabled=false
buzz_v1_retention_seconds=2592000
cors_origins=
relay_private_key=None
uds_path=None
health_port=8080
metrics_port=9102
partition_audit_interval_secs=900
partition_manager_create_enabled=true
partition_manager_advance_enabled=true
pubkey_allowlist_enabled=false
require_relay_membership=false
huddle_audio_available=true
mesh=MeshConfig { enabled: false, bind_addr: 0.0.0.0:3478, registry_refresh: 15s }
mesh_demo_echo=false
relay_owner_pubkey=None
relay_operator_api_origin=None
relay_operator_pubkeys=
multi_community_relay=true
operator_listener_delivery_urls=
storage_usage_delivery_url=None
opensearch=url=https://search.test/ basic_auth=None aws_sigv4=Some(aoss@ap-south-1) index_prefix=buzz- index_settings=IndexSettings { shards: None, replicas: None, refresh_interval: "30s" }
search_indexer_workers=2
allow_nip_oa_auth=false
klipy=None
media.s3_endpoint=http://localhost:9000
media.s3_access_key=buzz_dev
media.s3_secret_key=buzz_dev_secret
media.s3_bucket=buzz-media
media.s3_region= 
media.s3_addressing_style=Path
media.max_image_bytes=52428800
media.max_gif_bytes=10485760
media.max_video_bytes=524288000
media.max_video_duration_secs=1800
media.max_file_bytes=104857600
media.public_base_url=http://localhost:3000/media
media.upload_records_enabled=false
media.upload_ip_header=None
media.upload_port_header=None
media_read_mode=Off
media_max_concurrent_uploads=1
media_max_concurrent_uploads_per_pubkey=1
media_uploads_per_minute=30
audit_enabled=true
groups_enabled=true
workflow_agent_mentions=Any
workflow_allow_http_webhooks=false
ephemeral_ttl_override=None
git_repo_path=$TMP/alt-repos
git_pack_cache_path=$TMP/alt-repos/.pack-cache
git_max_pack_bytes=1000
git_max_repo_bytes=2000
git_pack_cache_max_bytes=10000
git_pack_cache_max_concurrent_populations=2
git_max_repos_per_pubkey=100
git_max_concurrent_ops=20
git_hook_hmac_secret=<random 64 hex>
push_enabled=false
push_executor_key_id=relay-v1
push_gateway_delivery_url=None
push_gateway_timeout_ms=2000
operator_listener_timeout_ms=5000
join_policy=None
invite_v1_invalid_after=None
admin=Some(AdminConfig { host: "[::1]:3000", auth: Nip98, web_dir: None })
web_dir=None
serve_git_web_gui=false
nip_fi=NipFiRelayConfig { mode: Shadow, source: Database, registry: IssuerRegistry { policies: {"https://issuer.test": IssuerPolicy { issuer: "https://issuer.test", command_audiences: ["https://relay.test"], token_class: DedicatedNipFi, freshness: OfflineJwt, algorithms: [ES256], skew_seconds: 30, maximum_assertion_age_seconds: 3600, maximum_status_age_seconds: None, jwks_source_contract: JwksSourceContract { jwks_uri: "https://issuer.test/.well-known/jwks.json", transport: PublicHttps, refresh_interval_seconds: 300, key_snapshot_hard_deadline_seconds: 3600 }, public_profile: false, public_issuer_label: None, id: AssertionPolicyId(c38485c2f0455190a7ed50971b98ee510a5ec8acc8eaccc349a543430c2cf306) }} }, communities: NipFiCommunities { by_host: {}, any_host: None }, jwks_configs: [IssuerJwksConfig { issuer: "https://issuer.test", contract: JwksSourceContract { jwks_uri: "https://issuer.test/.well-known/jwks.json", transport: PublicHttps, refresh_interval_seconds: 300, key_snapshot_hard_deadline_seconds: 3600 } }], max_connection_lifetime_secs: 60, command_configs: [("https://issuer.test", CommandIssuerEnvConfig { maximum_command_age_seconds: Some(30), authorized_principals: Some(["admin@issuer.test"]), deny_set_capacity: None })], profile_policies: [ProfilePolicy([REDACTED])], enforce_percent: 0, accept_shadow_disconnects: false, max_retained_disconnect_records_per_issuer: 50000 }
nip_fi_provision_binding=Some(ProvisionBindingPolicy { host_suffix: "provisioned.test", authorized_issuers: ["https://issuer.test"], configured_issuers: {"https://issuer.test"}, command_audiences: {"https://relay.test"} })
nip_fi_changes=false
nip_fi_resolver_bounds=ResolverBounds { negative_cache_max: 100000, max_inflight: 3, snapshot_max_rows: 1000000, refresh_timeout: 10s, max_pending_hosts: 1024, max_waiters: 4096, permit_wait: 50ms, lookup_timeout: 500ms }"##;
