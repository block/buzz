// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

use std::sync::Arc;

use tracing::{error, info, warn};
use tracing_subscriber::{fmt, prelude::*};

/// Stdout log directives when `RUST_LOG` is unset.
///
/// The relay and search log at info (`buzz_relay` also covers
/// `buzz_relay_mesh`, since targets match by prefix). The other workspace
/// crates that run inside the relay process log warnings and errors, so their
/// failures are visible without their info-level detail. Dependencies and the
/// per-query `buzz_datastore` spans stay off.
const DEFAULT_LOG_FILTER: &str = "buzz_relay=info,buzz_search=info,buzz_audit=warn,buzz_auth=warn,\
                                  buzz_db=warn,buzz_media=warn,buzz_pubsub=warn,buzz_workflow=warn";

fn log_filter<S>(rust_log: Option<&str>) -> telemetry::DirectiveFilter<S> {
    telemetry::directive_filter(rust_log.unwrap_or(DEFAULT_LOG_FILTER))
}

use buzz_audit::AuditService;
use buzz_auth::AuthService;
use buzz_db::{
    partition::{PartitionAudit, PARTITION_MANAGER_MONTHS_AHEAD},
    Db, DbConfig, Scope,
};
use buzz_pubsub::PubSubManager;
use buzz_search::SearchService;

use buzz_relay::config::{Config, MAX_DRAIN_JITTER_MS};
use buzz_relay::lifecycle::{BootTracker, LifecycleReason, StartupPhase};
use buzz_relay::metrics as relay_metrics;
use buzz_relay::process_env;
use buzz_relay::router::{build_health_router, build_router};
use buzz_relay::settings;
use buzz_relay::startup_steps::{StartupStep, StepTimer};
use buzz_relay::state::AppState;
use buzz_relay::storage_sweep;
use buzz_relay::telemetry;
use buzz_workflow::WorkflowEngine;
use tokio_util::sync::CancellationToken;

/// Publish the search outbox's depth and index lag every
/// [`buzz_search::outbox_metrics::SAMPLE_INTERVAL`], starting at a random
/// point in the first interval so a fleet restart does not sample in step.
/// Only while this relay holds the indexer lease (see `QueueGauges`): it
/// samples for the fleet, over the indexer's pool, so other relays never
/// connect to it.
async fn sample_search_outbox(
    outbox: buzz_db::search_outbox::SearchOutboxStore,
    gauges: buzz_search::outbox_metrics::QueueGauges,
) {
    let interval = buzz_search::outbox_metrics::SAMPLE_INTERVAL;
    tokio::time::sleep(interval.mul_f64(rand::random::<f64>())).await;
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        if let Err(error) = gauges.sample(&outbox).await {
            warn!(error_kind = %error.kind(), "search outbox sample failed");
        }
    }
}

fn relay_keypair_from_config(relay_private_key: Option<&str>) -> anyhow::Result<nostr::Keys> {
    let hex = relay_private_key.ok_or_else(|| {
        anyhow::anyhow!(
            "BUZZ_RELAY_PRIVATE_KEY must be set. Run `just bootstrap` for local \
             development or configure a stable 32-byte hex private key."
        )
    })?;
    nostr::Keys::parse(hex).map_err(|e| anyhow::anyhow!("invalid BUZZ_RELAY_PRIVATE_KEY: {e}"))
}

const USAGE_METRICS_LOCK_KEY: i64 = 0x4255_5A5A_4D45_5452;

/// Run one explicit partition catalog audit attempt.
///
/// `buzz_partition_audit_failures_total` counts failed explicit attempts: the
/// startup fallback audit and each periodic audit, or the periodic fallback
/// audit when advancement runs periodic maintenance. The audit inside
/// `maintain_partitions` is not an explicit attempt; its failure is counted
/// only through the fallback that follows it.
async fn counted_partition_audit(
    attempt: impl std::future::Future<Output = buzz_db::Result<PartitionAudit>>,
) -> buzz_db::Result<PartitionAudit> {
    let result = attempt.await;
    if result.is_err() {
        metrics::counter!("buzz_partition_audit_failures_total").increment(1);
    }
    result
}

/// Maintain startup partitions, falling back to a read-only audit on failure.
///
/// A maintenance failure alone never counts as an audit failure; a failed
/// fallback audit counts once.
async fn startup_partition_audit<F>(
    maintain: impl std::future::Future<Output = buzz_db::Result<PartitionAudit>>,
    fallback_audit: impl FnOnce() -> F,
) -> Option<PartitionAudit>
where
    F: std::future::Future<Output = buzz_db::Result<PartitionAudit>>,
{
    match maintain.await {
        Ok(audit) => Some(audit),
        Err(error) => {
            error!(%error, "Failed to ensure partitions");
            match counted_partition_audit(fallback_audit()).await {
                Ok(audit) => Some(audit),
                Err(error) => {
                    error!(%error, "Initial partition catalog audit failed");
                    None
                }
            }
        }
    }
}

/// Prompt retries allowed while rows timestamped now route to an empty catch-all
/// awaiting advancement. With the 5 s to 60 s backoff they span about five
/// minutes, after which the normal period applies until that changes.
const PARTITION_ADVANCE_RETRY_LIMIT: u32 = 8;

/// Retry missing diagnostics promptly, without tying audit recovery to readiness.
/// Also retries promptly, a bounded number of times, while the current month
/// routes to an empty catch-all awaiting advancement, so a failed first pass on
/// a fresh install does not wait a full period. Delays start after each attempt finishes, so slow audits
/// cannot cause bursts.
struct PartitionAuditSchedule {
    period: std::time::Duration,
    next_delay: std::time::Duration,
    retry_delay: std::time::Duration,
    has_completed_audit: bool,
    advance_pending: bool,
    advance_retries_left: u32,
}

impl PartitionAuditSchedule {
    /// `startup` is the startup attempt's outcome, as for [`Self::record_attempt`].
    fn new(period: std::time::Duration, startup: Option<bool>) -> Self {
        let mut schedule = Self {
            period,
            next_delay: std::time::Duration::ZERO,
            retry_delay: std::time::Duration::from_secs(5),
            has_completed_audit: false,
            advance_pending: false,
            advance_retries_left: PARTITION_ADVANCE_RETRY_LIMIT,
        };
        if startup.is_some() {
            schedule.record_attempt(startup);
        }
        schedule
    }

    async fn wait(&self) {
        tokio::time::sleep(self.next_delay).await;
    }

    /// Records one attempt: `None` when no audit completed, otherwise whether
    /// catch-all advancement is still pending. A completed audit counts even
    /// when its verdict is unsafe. A failed attempt keeps the last known
    /// pending state.
    fn record_attempt(&mut self, advance_pending: Option<bool>) {
        if let Some(pending) = advance_pending {
            self.has_completed_audit = true;
            self.advance_pending = pending;
        }
        if !self.advance_pending {
            self.advance_retries_left = PARTITION_ADVANCE_RETRY_LIMIT;
        }
        let retry = if !self.has_completed_audit {
            true
        } else if self.advance_pending && self.advance_retries_left > 0 {
            self.advance_retries_left -= 1;
            true
        } else {
            false
        };
        if retry {
            self.next_delay = self.retry_delay;
            self.retry_delay = self
                .retry_delay
                .saturating_mul(2)
                .min(std::time::Duration::from_secs(60));
        } else {
            self.next_delay = self.period;
            self.retry_delay = std::time::Duration::from_secs(5);
        }
    }
}

fn main() -> anyhow::Result<()> {
    let (runtime, boot) = BootTracker::start_before_runtime(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
    })
    .map_err(|error| anyhow::anyhow!("failed to build Tokio runtime: {error}"))?;
    runtime.block_on(run_relay_main(boot))
}

async fn run_relay_main(boot: BootTracker) -> anyhow::Result<()> {
    // Install the ring CryptoProvider for rustls. Required before any rustls
    // TLS connection (rediss:// to ElastiCache, wss://, S3 over TLS): both
    // aws-lc-rs and ring are compiled in transitively, so rustls can't
    // auto-select a provider and would panic at first use without this.
    let (mut boot, ()) = boot
        .run_required(
            StartupPhase::CryptoInit,
            || {
                rustls::crypto::ring::default_provider()
                    .install_default()
                    .map_err(|_provider| ())
            },
            |_error| LifecycleReason::ProviderConflict,
        )
        .map_err(|()| {
            anyhow::anyhow!(
                "failed to install rustls crypto provider: another provider is already installed"
            )
        })?;

    // JSON-only structured logs — simple, machine-parseable, CAKE-compatible.
    // If OTEL_EXPORTER_OTLP_ENDPOINT is set, also attach an OpenTelemetry tracing
    // layer that exports spans via OTLP gRPC alongside the JSON stdout logs.
    //
    // Build a single shared Resource (service.name=buzz-relay by default, overridable
    // via OTEL_SERVICE_NAME) for the trace provider so that Datadog can identify
    // spans under the correct service identity.
    let tracing_init = boot.start(StartupPhase::TracingInit);
    let resource = telemetry::service_resource();
    let tracer_init = telemetry::try_init_tracer(resource.clone());
    let otel_enabled = matches!(&tracer_init, telemetry::TracerInit::Enabled(_));
    let otel_layer = match &tracer_init {
        telemetry::TracerInit::Enabled(p) => {
            use opentelemetry::trace::TracerProvider as _;
            Some(tracing_opentelemetry::layer().with_tracer(p.tracer("buzz-relay")))
        }
        _ => None,
    };
    let trace_context_lookup = telemetry::TraceContextLookup::default();
    let trace_context_lookup_layer = otel_enabled.then(|| {
        trace_context_lookup
            .clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::OFF)
    });

    #[expect(
        clippy::disallowed_methods,
        reason = "read before logging starts, so before the settings snapshot"
    )]
    let rust_log = std::env::var("RUST_LOG").ok();
    #[expect(
        clippy::disallowed_methods,
        reason = "read before logging starts, so before the settings snapshot"
    )]
    let otel_filter = std::env::var("BUZZ_OTEL_FILTER").ok();
    tracing_subscriber::registry()
        .with(
            fmt::layer()
                .json()
                .event_format(trace_context_lookup.json_formatter(otel_enabled))
                .with_filter(log_filter(rust_log.as_deref())),
        )
        .with(
            otel_layer
                .map(|layer| layer.with_filter(telemetry::otel_filter(otel_filter.as_deref()))),
        )
        .with(trace_context_lookup_layer)
        .init();

    // Log any exporter-build failure now that the subscriber is installed.
    match &tracer_init {
        telemetry::TracerInit::Enabled(_) => tracing_init.succeed(),
        // Structured logging is installed regardless of whether optional OTLP
        // export is configured, so the phase itself completed successfully.
        telemetry::TracerInit::Disabled => tracing_init.succeed(),
        telemetry::TracerInit::ExporterBuildFailed(_) => {
            tracing_init.degrade(LifecycleReason::ExporterBuild);
            boot.mark_degraded(LifecycleReason::ExporterBuild);
            // Do not log the raw exporter error: OTLP endpoint URLs can carry
            // credentials. The bounded lifecycle reason is sufficient here.
            warn!("Failed to build OTLP trace exporter; distributed tracing disabled");
        }
    }

    info!("Starting buzz-relay");

    let (next_boot, (env, config)) = boot
        .run_required(StartupPhase::ConfigLoad, load_config, |_error| {
            LifecycleReason::ConfigInvalid
        })
        .map_err(|error| {
            error!("Invalid configuration: {error}");
            anyhow::anyhow!("Configuration error: {error}")
        })?;
    boot = next_boot;

    let key_failure = if config.relay_private_key.is_some() {
        LifecycleReason::RequiredInvalid
    } else {
        LifecycleReason::Missing
    };
    let (next_boot, relay_keypair) = boot.run_required(
        StartupPhase::KeyLoad,
        || relay_keypair_from_config(config.relay_private_key.as_deref()),
        |_error| key_failure,
    )?;
    boot = next_boot;
    info!(
        bind_addr = %config.bind_addr,
        relay_url = %config.relay_url,
        health_port = config.health_port,
        metrics_port = config.metrics_port,
        max_frame_bytes = config.max_frame_bytes,
        audit_enabled = config.audit_enabled,
        push_enabled = config.push_enabled,
        "Config loaded"
    );
    info!(
        mode = buzz_relay::nip_fi_config::mode_name(config.nip_fi.mode),
        enforce_percent = config.nip_fi.enforce_percent,
        "NIP-FI config loaded"
    );

    let usage_interval_secs = process_setting(&env, &settings::USAGE_METRICS_INTERVAL_SECS);
    let metrics_refresh_interval_secs =
        usage_interval_secs.max(config.partition_audit_interval.as_secs());
    let usage_idle_timeout_secs = process_env::usage_metrics_idle_timeout_secs(
        env.var(settings::USAGE_METRICS_IDLE_TIMEOUT_SECS.name)
            .ok()
            .as_deref(),
        metrics_refresh_interval_secs,
    );
    let dependency_sample_completion_republish_interval =
        buzz_relay::readiness::dependency_sample_completion_republish_interval(
            usage_idle_timeout_secs,
        );
    let (boot, ()) = boot.run_required(
        StartupPhase::MetricsBind,
        || relay_metrics::try_install(config.metrics_port, usage_idle_timeout_secs),
        |error| match error.failure() {
            relay_metrics::MetricsInstallFailure::Bind => LifecycleReason::Bind,
            relay_metrics::MetricsInstallFailure::RecorderConflict => {
                LifecycleReason::RecorderConflict
            }
            relay_metrics::MetricsInstallFailure::ExporterBuild => LifecycleReason::ExporterBuild,
        },
    )?;
    boot.finish();
    metrics::gauge!("buzz_audit_enabled").set(if config.audit_enabled { 1.0 } else { 0.0 });
    metrics::gauge!("buzz_push_enabled").set(if config.push_enabled { 1.0 } else { 0.0 });
    info!(
        port = config.metrics_port,
        idle_timeout_secs = usage_idle_timeout_secs,
        completion_republish_secs = dependency_sample_completion_republish_interval.as_secs(),
        "Prometheus metrics exporter started"
    );

    // Before the database: a provider misconfiguration fails startup at once.
    let feature_flags = Arc::new(
        buzz_relay::settings::provider::FeatureFlags::from_snapshot(Arc::clone(&env)).await?,
    );

    let db_defaults = DbConfig::default();
    let db_config = DbConfig {
        push_enabled: config.push_enabled,
        require_relay_membership: config.require_relay_membership,
        pubkey_allowlist_enabled: config.pubkey_allowlist_enabled,
        nip_fi_accept_shadow_disconnects: config.nip_fi.mode.enforces()
            && config.nip_fi.accept_shadow_disconnects,
        nip_fi_community_policy: config.nip_fi.community_policy(),
        max_communities_per_owner: process_setting(&env, &settings::MAX_COMMUNITIES_PER_OWNER),
        database_url: config.database_url.clone(),
        read_database_url: config.read_database_url.clone(),
        replica_read_max_age_ms: config.replica_read_max_age_ms,
        replica_fence_probe_interval_ms: config.replica_fence_probe_interval_ms,
        max_connections: config.db_pool_size,
        read_max_connections: config.db_read_pool_size,
        primary_search_max_connections: config
            .db_primary_search_pool_size
            .unwrap_or(db_defaults.primary_search_max_connections),
        read_min_connections: config.db_read_pool_min,
        max_lifetime_secs: config
            .db_max_lifetime_secs
            .unwrap_or(db_defaults.max_lifetime_secs),
        max_lifetime_jitter_secs: config
            .db_max_lifetime_jitter_secs
            .unwrap_or(db_defaults.max_lifetime_jitter_secs),
        ..db_defaults
    }
    .with_session_timeouts(|name| env.var(name).ok());
    let step = StepTimer::start(StartupStep::DbConnect);
    let db = Db::new(&db_config).await.map_err(|e| {
        error!("Failed to connect to Postgres: {e}");
        anyhow::anyhow!("DB connection failed: {e}")
    })?;
    step.finish();
    // Activity rows serve only `/buzz/v1`: while it is off, messages leave
    // them alone and the writer takes no serving-pool connections.
    buzz_db::activity::set_writer_enabled(config.buzz_v1_enabled);
    if db.has_read_pool() {
        info!("Postgres connected (writer + lazy read replica pool)");
        // Reader-down at boot must not crash or block the relay; this warn-only
        // ping is the sole boot-time visibility that the replica is unreachable
        // (the lazy pool dials nothing at construction). On success it also
        // fills the reader's warm floor in the background.
        db.spawn_read_pool_boot_ping();
    } else {
        info!("Postgres connected");
    }

    let auto_migrate = process_setting(&env, &settings::AUTO_MIGRATE);
    if auto_migrate {
        let step = StepTimer::start(StartupStep::DbMigrate);
        db.migrate().await.map_err(|e| {
            error!("Failed to run database migrations: {e}");
            anyhow::anyhow!("Database migration failed: {e}")
        })?;
        step.finish();
        info!("Database migrations complete");
    } else {
        info!("Skipping database migrations because BUZZ_AUTO_MIGRATE is not enabled");
    }

    let partition_policy = buzz_db::partition::PartitionMaintenancePolicy {
        create_enabled: config.partition_manager_create_enabled,
        advance_enabled: config.partition_manager_advance_enabled,
    };
    let mut step = StepTimer::start(StartupStep::PartitionEnsure);
    let startup_partition_audit = startup_partition_audit(
        async {
            db.maintain_partitions(PARTITION_MANAGER_MONTHS_AHEAD, partition_policy)
                .await
                .inspect_err(|_| step.degrade())
        },
        || db.audit_partitions(PARTITION_MANAGER_MONTHS_AHEAD),
    )
    .await;
    step.finish();

    let step = StepTimer::start(StartupStep::DeletionFenceVerify);
    db.validate_deletion_serving_catalog().await.map_err(|e| {
        error!("Community deletion serving-fence validation failed: {e}");
        anyhow::anyhow!("Community deletion serving fence is unsafe: {e}")
    })?;
    info!("Community deletion serving fences verified");
    step.finish();

    // The ordered heartbeat probe opens replica routing only after a
    // successful sample. Errors keep cursor reads on the writer.
    let step = StepTimer::start(StartupStep::ReplicaFenceProbe);
    if db.spawn_fence_probe() {
        info!("Replica fence probe started");
    }
    step.finish();

    // NIP-43: if membership enforcement is on, a valid owner pubkey is required.
    // config.rs already strips invalid values with a warning; catch the resulting
    // None here so we fail fast with a clear message rather than starting a relay
    // that no one can administer.
    if config.require_relay_membership && config.relay_owner_pubkey.is_none() {
        error!(
            "BUZZ_REQUIRE_RELAY_MEMBERSHIP=true but RELAY_OWNER_PUBKEY is not set or invalid. \
             Set RELAY_OWNER_PUBKEY to a valid 64-char hex pubkey."
        );
        return Err(anyhow::anyhow!(
            "RELAY_OWNER_PUBKEY required when BUZZ_REQUIRE_RELAY_MEMBERSHIP=true"
        ));
    }

    // NIP-43: relay membership requires a stable signing key.
    // Check this before any DB mutations so we fail fast — no point backfilling
    // or bootstrapping if we'll reject the config anyway.
    if config.require_relay_membership && config.relay_private_key.is_none() {
        return Err(anyhow::anyhow!(
            "BUZZ_RELAY_PRIVATE_KEY is required when BUZZ_REQUIRE_RELAY_MEMBERSHIP=true. \
             NIP-43 events signed with an ephemeral key become unverifiable after restart."
        ));
    }

    // NIP-43 / multi-tenant: seed the deployment's *own* community before any
    // membership backfill or owner bootstrap, so those writes are scoped to a
    // real `(community_id, pubkey)` and not a global pubkey. The host is derived
    // from `relay_url` with the *same* normalization request resolution uses
    // (`relay_url_authority` → `normalize_host`), so the bootstrapped owner lands
    // in exactly the community that live requests for this host will resolve to.
    //
    // `ensure_configured_community` is idempotent, so this is safe to run every
    // startup. An empty authority (unparseable `relay_url`)
    // is a misconfiguration — fail fast when membership is enforced rather than
    // seeding an empty-host community that no request can ever resolve to.
    let mut step = StepTimer::start(StartupStep::MembershipBootstrap);
    let deployment_community = {
        use buzz_relay::handlers::community_provisioning::{
            ensure_deployment_community, verify_reserved_hosts_unbound,
        };
        if let Some(policy) = config.nip_fi_provision_binding.as_ref() {
            verify_reserved_hosts_unbound(&db, policy).await?;
        }
        let host = buzz_relay::tenant::relay_url_authority(&config.relay_url);
        if host.is_empty() && config.require_relay_membership {
            return Err(anyhow::anyhow!(
                "Cannot derive a community host from BUZZ_RELAY_URL ({:?}); a resolvable host is required when BUZZ_REQUIRE_RELAY_MEMBERSHIP=true",
                config.relay_url
            ));
        }
        match ensure_deployment_community(&db, config.nip_fi_provision_binding.as_ref(), &host)
            .await
        {
            Ok(Some(record)) => {
                info!(host = %record.host, community = %record.id, "Deployment community ensured");
                Some(buzz_core::tenant::TenantContext::resolved(
                    record.id,
                    record.host,
                ))
            }
            Ok(None) => {
                step.degrade();
                error!(
                    relay_url = %config.relay_url,
                    "Could not derive a community host from relay_url; skipping membership backfill/bootstrap (non-fatal, membership not required)"
                );
                None
            }
            Err(e) => {
                if config.require_relay_membership {
                    error!("Fatal: failed to ensure deployment community with membership enforcement enabled: {e}");
                    return Err(anyhow::anyhow!(
                        "Failed to ensure deployment community (required when BUZZ_REQUIRE_RELAY_MEMBERSHIP=true): {e}"
                    ));
                }
                step.degrade();
                error!("Failed to ensure deployment community (non-fatal, membership not required): {e}");
                None
            }
        }
    };

    // NIP-43: migrate any existing pubkey_allowlist entries to relay_members.
    // Idempotent — safe to run every startup. Must run before bootstrap_owner
    // so that existing allowlist users become relay members before the owner
    // is promoted (otherwise enabling membership locks everyone out).
    //
    // Both steps write the NIP-43 membership list in their own transaction.
    // This listener isn't up yet, but in a rolling deploy other replicas have
    // live subscribers; the newest list is fanned out once pub/sub is ready.
    let mut startup_membership_list = None;
    if let Some(tenant) = &deployment_community {
        match db
            .backfill_from_allowlist(Scope::Home(tenant.community()), &relay_keypair)
            .await
            .map(|write| {
                if write.snapshot.is_some() {
                    startup_membership_list = write.snapshot;
                }
                write.outcome
            }) {
            Ok(0) => {}
            Ok(n) => info!("Backfilled {n} pubkey_allowlist entries into relay_members"),
            Err(e) => {
                if config.require_relay_membership {
                    error!(
                        "Fatal: failed to backfill allowlist with membership enforcement enabled: {e}"
                    );
                    return Err(anyhow::anyhow!(
                        "Failed to backfill pubkey_allowlist (required when BUZZ_REQUIRE_RELAY_MEMBERSHIP=true): {e}"
                    ));
                } else {
                    step.degrade();
                    error!("Failed to backfill pubkey_allowlist (non-fatal): {e}");
                }
            }
        }
    }

    // NIP-43: ensure the configured relay owner always holds the owner role
    // within the deployment community.
    if let (Some(tenant), Some(owner_pubkey)) =
        (&deployment_community, config.relay_owner_pubkey.as_ref())
    {
        match db
            .bootstrap_owner(
                Scope::Home(tenant.community()),
                owner_pubkey,
                &relay_keypair,
            )
            .await
            .map(|write| {
                if write.snapshot.is_some() {
                    startup_membership_list = write.snapshot;
                }
                write.outcome
            }) {
            Ok(()) => info!(pubkey = %owner_pubkey, "Relay owner bootstrapped"),
            Err(e) => {
                if config.require_relay_membership {
                    // Membership enforcement is on — a missing owner means no one
                    // can administer the relay. Fail fast rather than silently start
                    // in a broken state.
                    error!("Fatal: failed to bootstrap relay owner with membership enforcement enabled: {e}");
                    return Err(anyhow::anyhow!(
                        "Failed to bootstrap relay owner (required when BUZZ_REQUIRE_RELAY_MEMBERSHIP=true): {e}"
                    ));
                } else {
                    step.degrade();
                    error!(
                        "Failed to bootstrap relay owner (non-fatal, membership not required): {e}"
                    );
                }
            }
        }
    }
    step.finish();

    let (audit, audit_metrics_log) = if config.audit_enabled {
        let step = StepTimer::start(StartupStep::AuditConnect);
        let audit_log = buzz_db::AuditLog::connect(&db_config)
            .await
            .map_err(|e| anyhow::anyhow!("Audit DB connection failed: {e}"))?;
        step.finish();
        info!("Audit service ready");
        let metrics_log = audit_log.clone();
        (Some(AuditService::new(audit_log)), Some(metrics_log))
    } else {
        info!("Audit logging disabled by BUZZ_AUDIT_ENABLED");
        (None, None)
    };

    let step = StepTimer::start(StartupStep::RedisConnect);
    // One-time bootstrap gate, deliberately before AppState and therefore before
    // the health listener binds. Post-start Redis failures are dependency
    // failures and must never move readiness; never having connected at all is
    // a broken deployment, not a blip.
    buzz_relay::state::verify_redis_command_path(&config.redis_url).await?;
    let redis_pool = buzz_pubsub::redis_connection(&config.redis_url)
        .map_err(|e| anyhow::anyhow!("Redis connection setup failed: {e}"))?;
    let redis_health_pool = redis_pool.clone(); // cheap Arc clone — shared with AppState
    info!("Redis command path connected");
    let pubsub = Arc::new(
        PubSubManager::new(&config.redis_url, redis_pool)
            .await
            .map_err(|e| anyhow::anyhow!("PubSub init failed: {e}"))?,
    );
    info!("Redis pub/sub connected");
    step.finish();

    // Spawn Redis pub/sub subscriber for multi-node fan-out.
    // Events published by other relay instances are received here and
    // fanned out to local WebSocket subscribers.
    let pubsub_for_sub = Arc::clone(&pubsub);
    tokio::spawn(async move { pubsub_for_sub.run_subscriber().await });

    // Spawn Redis pub/sub subscriber for cross-pod cache-key invalidation.
    // Membership / visibility changes on other pods are received here and the
    // matching local moka caches are dropped (via the consumer loop below).
    let pubsub_for_cache = Arc::clone(&pubsub);
    tokio::spawn(async move { pubsub_for_cache.run_cache_invalidation_subscriber().await });

    // Spawn Redis pub/sub subscriber for cross-pod connection-control commands.
    // Bans recorded on other pods are received here and applied to any local
    // sockets (via the consumer loop below), enforcing live disconnect fan-out.
    let pubsub_for_conn_ctrl = Arc::clone(&pubsub);
    tokio::spawn(async move { pubsub_for_conn_ctrl.run_conn_control_subscriber().await });

    // Spawn Redis pub/sub subscriber for NIP-FI cross-pod disconnect commands.
    // Remote pods publish to this global channel after accepting a disconnect
    // command; every pod merges the deny entry and closes matching sessions.
    // Subscribe before the Redis subscriber starts so messages buffer (up to the
    // channel capacity) instead of being dropped until the consumer below runs.
    let nip_fi_disconnect_rx = pubsub.subscribe_nip_fi_disconnect();
    let nip_fi_subscription = pubsub.watch_nip_fi_subscription();
    let pubsub_for_nip_fi = Arc::clone(&pubsub);
    let nip_fi_channels = buzz_relay::api::nip_fi::disconnect_subscribe_channels(
        config.nip_fi.mode,
        config.nip_fi.accept_shadow_disconnects,
    );
    tokio::spawn(async move {
        pubsub_for_nip_fi
            .run_nip_fi_disconnect_subscriber(nip_fi_channels)
            .await
    });

    let auth = AuthService::new();

    // Postgres FTS: the searchable row IS the persisted event row (its
    // `tsvector` column is populated by the `insert_event` write), so there is
    // no external collection to provision — the search service just queries the
    // same Postgres over its own pool (see `buzz_db::SearchStore::connect`).
    let search_store = buzz_db::SearchStore::connect(&db_config)
        .map_err(|e| anyhow::anyhow!("Search DB URL is invalid: {e}"))?;
    let search_metrics_store = search_store.clone();

    // With an OpenSearch address, admission queues searchable events in the
    // search outbox, the indexer (spawned below) drains it, and the
    // `buzz.relay.search.backend` flag chooses for the whole relay whether searches use
    // Postgres, shadow OpenSearch, or OpenSearch. Without one, Postgres
    // serves every search and the flag is never read.
    let search_index = match &config.opensearch {
        Some(opensearch) => {
            let index = buzz_search::opensearch::SearchIndex::new(opensearch)
                .map_err(|e| anyhow::anyhow!("OpenSearch client: {}", e.kind()))?;
            db.enable_search_outbox()
                .await
                .map_err(|e| anyhow::anyhow!("search outbox: {e}"))?;
            info!(url = %opensearch.url, "search outbox enabled");
            // Exiting here halts a rolling update on its first new pod while
            // the old pods keep serving the active index.
            buzz_search::target::check_active_mapping_at_startup(&db.search_index_store())
                .await
                .map_err(|e| {
                    error!("Search index startup check failed: {e}");
                    anyhow::anyhow!("search index startup check: {e}")
                })?;
            Some(index)
        }
        None => None,
    };
    let search = match &search_index {
        Some(index) => SearchService::with_opensearch_switch(
            search_store,
            index.clone(),
            search_backend_getter(&feature_flags),
        )
        // The registry is read from the primary: deleting a replaced index
        // waits out the search cache, not a replica's lag.
        .with_index_registry(db.search_index_store()),
        None => SearchService::new(search_store),
    };
    info!(
        replica = config.read_database_url.is_some(),
        opensearch = search_index.is_some(),
        "Search service ready"
    );
    // The indexer's claim transactions stay open across each bulk request,
    // so they get a writer pool of their own; it connects only on the relay
    // that holds the indexer lease. It is sized from the startup worker
    // count, which the indexer's flags can lower but never raise.
    let search_indexer = match search_index {
        Some(index) => {
            let pool =
                buzz_db::SearchIndexerPool::connect(&db_config, config.search_indexer_workers)
                    .map_err(|e| anyhow::anyhow!("Search indexer DB URL is invalid: {e}"))?;
            let indexer = buzz_search::indexer::Indexer::new(db.clone(), index)
                .with_pool(&pool)
                .with_batch_size(config.search_indexer_batch_size)
                .with_flags(search_indexer_flags_getter(&feature_flags));
            Some((indexer, pool))
        }
        None => None,
    };
    let search_indexer_metrics_pool = search_indexer.as_ref().map(|(_, pool)| pool.clone());

    let workflow_config = buzz_workflow::WorkflowConfig {
        agent_mentions: config.workflow_agent_mentions,
        allow_http_webhooks: config.workflow_allow_http_webhooks,
        ..Default::default()
    };
    let workflow_engine = Arc::new(WorkflowEngine::new(db.clone(), workflow_config));

    config
        .media
        .validate()
        .map_err(|e| anyhow::anyhow!("invalid media config: {e}"))?;
    let media_storage = buzz_media::MediaStorage::new(&config.media)
        .map_err(|e| anyhow::anyhow!("failed to initialize media storage: {e}"))?;
    info!("Media storage connected");

    let (mut app_state, audit_shutdown) = AppState::new(
        config.clone(),
        db,
        redis_health_pool,
        audit,
        pubsub,
        auth,
        search,
        Arc::clone(&workflow_engine),
        relay_keypair,
        media_storage,
    );
    app_state.feature_flags = Arc::clone(&feature_flags);
    #[cfg(feature = "git-auth-trace")]
    if let Some(path) = env
        .var_os(settings::GIT_RELAY_TRACE.name)
        .filter(|p| !p.is_empty())
    {
        let trace_path = std::path::Path::new(&path);
        let sink = buzz_relay::conformance::open_git_auth_jsonl_sink(trace_path).map_err(|e| {
            anyhow::anyhow!(
                "BUZZ_GIT_RELAY_TRACE failed to open {}: {e}",
                trace_path.display()
            )
        })?;
        app_state.git_auth_tracer = Some(sink);
    }
    #[cfg(feature = "nip-fi-conformance-breakpoint")]
    if process_setting(&env, &settings::NIP_FI_CONFORMANCE_BREAKPOINT) {
        let synthetic_fault = match env.var(settings::NIP_FI_CONFORMANCE_SYNTHETIC_FAULT.name) {
            Ok(raw) if !raw.trim().is_empty() => Some(
                buzz_relay::conformance::SyntheticFault::parse(&raw)
                    .map_err(|e| anyhow::anyhow!(e))?,
            ),
            _ => None,
        };
        let (enabled_communities, grant_rows) = app_state
            .db
            .nip_fi_virtual_state_counts()
            .await
            .map_err(|e| {
                anyhow::anyhow!("NIP-FI conformance breakpoint startup check failed: {e}")
            })?;
        if enabled_communities > 0 || grant_rows > 0 {
            return Err(anyhow::anyhow!(
                "NIP-FI conformance breakpoint requires a closed empty-allowlist start: found {enabled_communities} enabled community(ies) and {grant_rows} virtual grant row(s); missing prior history would misreport legitimate grants as model violations"
            ));
        }
        app_state.fi_tracer = Arc::new(buzz_relay::conformance::BreakpointFiTracer::halting(
            synthetic_fault,
        ));
        tracing::warn!(
            exit_code = buzz_relay::conformance::NIP_FI_BREAKPOINT_EXIT_CODE,
            synthetic_fault = ?synthetic_fault,
            "NIP-FI conformance breakpoint armed: model invariant violations will halt the relay"
        );
    }
    // NIP-FI S4: construct deny map + command verifier from startup config,
    // before Arc::new so we can mutate app_state directly. The installer does
    // no JWKS I/O; the warm + refresh block below is the single key lifecycle
    // owner for the shared source both verifiers read.
    {
        let nip_fi = &config.nip_fi;
        if let Some(key_source) = app_state.nip_fi_jwks_source.clone() {
            buzz_relay::api::nip_fi::install_nip_fi_command_components(
                &mut app_state.nip_fi_deny_map,
                &mut app_state.nip_fi_command_verifier,
                nip_fi.mode,
                &nip_fi.registry,
                key_source,
                &nip_fi.command_configs,
            )
            .map_err(|e| anyhow::anyhow!("NIP-FI startup failed: {e}"))?;
            // Closed until the consumer below restores it from Redis.
            if let Some(deny_map) = app_state.nip_fi_deny_map.as_deref() {
                deny_map.begin_restore();
            }
        } else if nip_fi.mode.evaluates() && !nip_fi.is_virtual_only() {
            return Err(anyhow::anyhow!(
                "NIP-FI: failed to construct JWKS key source \
                 (empty or duplicate issuer config)"
            ));
        }
    }
    // NIP-FI database community source. The startup load runs before any
    // listener binds, so the pod can never report ready without a snapshot;
    // a failed load fails startup and the orchestrator retries.
    if config.nip_fi.builds_resolver() {
        let step = StepTimer::start(StartupStep::NipFiSnapshotLoad);
        // `Config::from_env` refuses the database source without it.
        let policy = config
            .nip_fi_provision_binding
            .clone()
            .ok_or_else(|| anyhow::anyhow!("NIP-FI: no provisioning binding policy"))?;
        let registry = config
            .nip_fi
            .registry
            .all_policies()
            .map(|p| p.issuer().to_owned())
            .collect();
        let resolver = Arc::new(buzz_relay::nip_fi_resolver::DatabaseResolver::new(
            Arc::new(app_state.db.clone()),
            policy,
            registry,
            config.nip_fi_resolver_bounds.clone(),
        ));
        resolver
            .refresh()
            .await
            .map_err(|e| anyhow::anyhow!("NIP-FI: startup binding snapshot load failed: {e:?}"))?;
        step.finish();
        info!("NIP-FI: binding snapshot loaded");
        app_state.nip_fi_resolver = Some(resolver);
    }
    metrics::gauge!("buzz_nip_fi_required_admission_ready").set(
        if app_state.nip_fi_required_admission_ready() {
            1.0
        } else {
            0.0
        },
    );
    // Data backfill definitions (docs/data-backfills.md), shared by the
    // worker and the operator API. A duplicate stable ID fails startup.
    app_state.backfills = Arc::new(
        buzz_relay::backfill::registrations(process_setting(&env, &settings::EXAMPLE_BACKFILL))
            .and_then(|registrations| {
                buzz_relay::backfill::Catalog::new(
                    registrations,
                    process_setting(&env, &settings::AUTOMATIC_BACKFILLS),
                )
            })
            .map_err(|e| {
                error!("Backfill startup failed: {e:#}");
                anyhow::anyhow!("Backfill startup failed: {e:#}")
            })?,
    );
    let state = Arc::new(app_state);
    // Concurrency caps follow their flags from the first request: apply them
    // once before serving, then keep re-reading them.
    let concurrency_gates = buzz_relay::concurrency_limits::relay_gates(&state);
    buzz_relay::concurrency_limits::apply(&feature_flags, &concurrency_gates);
    let concurrency_limits_cancel = CancellationToken::new();
    tokio::spawn(buzz_relay::concurrency_limits::run(
        Arc::clone(&feature_flags),
        concurrency_gates,
        concurrency_limits_cancel.clone(),
    ));
    if let Some(tenant) = &deployment_community {
        buzz_relay::handlers::side_effects::fan_out_nip43_membership_list(
            tenant,
            &state,
            startup_membership_list,
        )
        .await;
    }
    let startup_partition_attempt = startup_partition_audit
        .as_ref()
        .map(|audit| audit.awaits_catch_all_advance(partition_policy));
    if let Some(audit) = startup_partition_audit {
        state.record_partition_audit(audit);
    }

    // The periodic path is read-only unless catch-all advancement is enabled.
    // Maintenance takes no lock when the runway is already complete, so a
    // periodic attempt usually costs one catalog audit.
    {
        let partition_state = Arc::clone(&state);
        let audit_interval = state.config.partition_audit_interval;
        tokio::spawn(async move {
            let mut schedule =
                PartitionAuditSchedule::new(audit_interval, startup_partition_attempt);
            loop {
                schedule.wait().await;
                let db = &partition_state.db;
                let result = if partition_policy.advance_enabled {
                    match db
                        .maintain_partitions(PARTITION_MANAGER_MONTHS_AHEAD, partition_policy)
                        .await
                    {
                        Ok(audit) => Ok(audit),
                        Err(error) => {
                            warn!(%error, "Periodic partition maintenance failed");
                            counted_partition_audit(
                                db.audit_partitions(PARTITION_MANAGER_MONTHS_AHEAD),
                            )
                            .await
                        }
                    }
                } else {
                    counted_partition_audit(db.audit_partitions(PARTITION_MANAGER_MONTHS_AHEAD))
                        .await
                };
                schedule.record_attempt(
                    result
                        .as_ref()
                        .ok()
                        .map(|audit| audit.awaits_catch_all_advance(partition_policy)),
                );
                match result {
                    Ok(audit) => partition_state.record_partition_audit(audit),
                    Err(error) => warn!(%error, "Periodic partition catalog audit failed"),
                }
            }
        });
    }

    // NIP-FI JWKS warm + background refresh.
    //
    // Per [FI-TRACE-DEPENDENCY-FAIL-CLOSED]: a JWKS warm failure at startup
    // MUST NOT abort the relay. The relay starts and every FI ingress (HTTP and
    // WebSocket upgrade) denies with `authorization_unavailable` (503) until a
    // snapshot lands. The supervised background loop owns recovery, seeded
    // from each issuer's warm result.
    //
    // The refresh task is owned: a `CancellationToken` + `JoinHandle` let the
    // process cancel it cleanly on shutdown instead of leaking the task.
    let jwks_refresh_cancel = CancellationToken::new();
    // The binding refresh loop stops with the JWKS loop on shutdown.
    if let Some(resolver) = state.nip_fi_resolver.clone() {
        tokio::spawn(resolver.run_refresh_loop(jwks_refresh_cancel.child_token()));
    }
    let jwks_refresh_handle = if let Some(jwks_source) = state.nip_fi_jwks_source.clone() {
        let jwks_configs = state.config.nip_fi.jwks_configs.clone();
        info!(
            issuer_count = jwks_configs.len(),
            "NIP-FI: warming JWKS snapshots"
        );
        let issuer_ids: Vec<String> = jwks_configs.iter().map(|c| c.issuer.clone()).collect();
        let mut step = StepTimer::start(StartupStep::NipFiJwksWarm);
        let warmed = warm_nip_fi_jwks_snapshots(&jwks_source, &issuer_ids).await;
        if warmed.iter().any(|ok| !ok) {
            // FI ingress fails closed until the refresh loop lands a snapshot.
            step.degrade();
        }
        step.finish();
        let issuers = jwks_configs
            .iter()
            .zip(warmed)
            .map(|(c, warmed)| {
                (
                    c.issuer.clone(),
                    c.contract.refresh_interval_seconds(),
                    warmed,
                )
            })
            .collect();
        Some(tokio::spawn(run_jwks_refresh_supervisor(
            issuers,
            move |issuer: &str| {
                let src = Arc::clone(&jwks_source);
                let iss = issuer.to_owned();
                async move { src.get_snapshot(&iss).await.is_some() }
            },
            jwks_refresh_cancel.clone(),
        )))
    } else {
        None
    };

    // Git-on-object-storage: admit the configured S3/MinIO backend against the
    // linearizable conditional-write axiom (A3) before serving git traffic.
    // Failure is fatal: a backend that cannot satisfy pointer CAS invalidates
    // the manifest-pointer protocol. This is a deployment gate, not a proof.
    // It runs before the mesh boots so a pod that fails it never publishes a
    // mesh ready record for peers to dial.
    if process_setting(&env, &settings::GIT_CONFORMANCE_PROBE) {
        let race_width = process_setting(&env, &settings::GIT_PROBE_WRITERS);
        let race_rounds = process_setting(&env, &settings::GIT_PROBE_ROUNDS);
        let cfg = buzz_relay::api::git::store::ProbeConfig {
            race_width,
            race_rounds,
        };
        tracing::info!(
            race_width,
            race_rounds,
            "running git object-store conformance probe (A3 gate)"
        );
        let step = StepTimer::start(StartupStep::GitConformanceProbe);
        let report = state
            .git_store
            .run_conformance_probe(cfg)
            .await
            .map_err(|e| anyhow::anyhow!("git conformance probe failed: {e}"))?;
        step.finish();
        tracing::info!(
            race_width = report.race_width,
            race_rounds = report.race_rounds,
            transport_drops = report.transport_drops,
            "git object-store backend admitted: A3 conformance probe passed"
        );
    }

    // Inter-relay mesh (BUZZ_MESH seam). `boot_mesh` returns None when the
    // kill switch is off — nothing is bound, published, or spawned, so the
    // relay behaves byte-identically to a build without the mesh. When
    // enabled, a misconfigured mesh is fatal here (bind/Redis failure): an
    // operator who asked for the mesh gets it or gets told why not.
    let step = StepTimer::start(StartupStep::MeshBoot);
    if let Some(handle) = buzz_relay::mesh_boot::boot_mesh(
        &state.config,
        &env,
        state.redis_pool.clone(),
        state.db.clone(),
        &state.relay_keypair,
        Arc::clone(&state.shutting_down),
    )
    .await?
    {
        let runtime_id = handle.local_runtime_id;
        // Register the per-profile inbound consumers (huddle datagram fan-in,
        // HuddleControl accept loop, reliable-stream accept + optional
        // BUZZ_MESH_DEMO_ECHO) before peers can route traffic here.
        handle.wire_consumers(
            Arc::clone(&state.audio_rooms),
            state.config.mesh_demo_echo,
            Arc::clone(&state.shutting_down),
        );
        if state.mesh.set(handle).is_err() {
            unreachable!("mesh handle is set exactly once, right here");
        }
        info!(runtime_id = %runtime_id, "Inter-relay mesh started");
    }
    step.finish();

    // Repair legacy NIP-29 channel rosters that were persisted while the
    // canonical member query still truncated at 1,000 rows.
    let mut step = StepTimer::start(StartupStep::LargeRosterReconcile);
    match buzz_relay::handlers::side_effects::reconcile_large_channel_member_snapshots(&state).await
    {
        Ok(summary) => {
            if summary.failed > 0 {
                step.degrade();
            }
            if summary.repaired > 0 || summary.failed > 0 {
                info!(
                    count = summary.repaired,
                    failed = summary.failed,
                    "large channel member snapshots reconciled on startup"
                );
            }
        }
        Err(error) => {
            step.degrade();
            tracing::warn!(%error, "large channel member snapshot startup reconciliation failed")
        }
    }
    step.finish();

    // Republish discovery events (kinds 39000–39002) that a failed
    // post-commit emission left missing, for channels created in the last
    // BUZZ_DISCOVERY_REPAIR_LOOKBACK_HOURS (default 72; 0 turns it off). It
    // runs in the background so startup does not wait on it; replicas that
    // race on one channel are fenced by its replacement locks.
    let discovery_lookback_hours =
        process_setting(&env, &settings::DISCOVERY_REPAIR_LOOKBACK_HOURS);
    info!(
        lookback_hours = discovery_lookback_hours,
        enabled = discovery_lookback_hours > 0,
        "missing channel discovery startup repair configured"
    );
    if discovery_lookback_hours > 0 {
        let repair_state = Arc::clone(&state);
        tokio::spawn(async move {
            let result =
                buzz_relay::handlers::discovery_repair::reconcile_missing_channel_discovery(
                    &repair_state,
                    buzz_relay::handlers::discovery_repair::lookback(discovery_lookback_hours),
                )
                .await;
            log_discovery_repair_result(discovery_lookback_hours, result);
        });
    } else {
        log_discovery_repair_result(discovery_lookback_hours, Ok(Default::default()));
    }

    // Republish discovery events (kinds 39000–39002) for every channel in the
    // deployment's community that lacks any of them (e.g. seeded via direct
    // SQL inserts). Only runs when BUZZ_RECONCILE_CHANNELS is set (dev/CI);
    // production relays use the lookback sweep above.
    if process_setting(&env, &settings::RECONCILE_CHANNELS) {
        let reconcile_state = Arc::clone(&state);
        tokio::spawn(async move {
            // Resolve the deployment's community from the configured relay URL
            // host (dev/CI runs single-community), failing closed if the host
            // isn't mapped — the reconciler is community-scoped now, so there is
            // no global "all channels" sweep.
            let tenant = match buzz_relay::tenant::bind_deployment_community(
                &reconcile_state.db,
                &reconcile_state.config.relay_url,
            )
            .await
            {
                Ok(ctx) => ctx,
                Err(e) => {
                    tracing::warn!(
                        error = ?e,
                        "channel reconciliation skipped: relay host is not mapped to a community"
                    );
                    return;
                }
            };
            // Try immediately, then retry every 5s for up to 2 minutes.
            // Handles CI pattern: relay starts → seed script inserts data → reconciliation.
            for attempt in 0..24u32 {
                if attempt > 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                match buzz_relay::handlers::side_effects::reconcile_channel_events(
                    &tenant,
                    &reconcile_state,
                )
                .await
                {
                    Ok(()) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "channel reconciliation attempt failed");
                    }
                }
            }
        });
    }

    // Wire the action sink — must happen after AppState (which creates
    // sub_registry, conn_manager) and before the cron loop starts.
    let action_sink = Arc::new(buzz_relay::workflow_sink::RelayActionSink::new(&state));
    workflow_engine.set_action_sink(action_sink);

    // Start the cron loop AFTER the action sink is wired.
    let wf_cron = Arc::clone(&workflow_engine);
    tokio::spawn(async move { wf_cron.run().await });

    // Ephemeral channel reaper — archives channels whose TTL deadline has passed.
    // Runs every 60s, matching the workflow cron loop pattern. The SQL UPDATE
    // uses `archived_at IS NULL` as a guard, so concurrent runs from multiple
    // pods are harmless (at worst, duplicate system messages — same trade-off
    // as the workflow cron loop). Will be upgraded to use pg_advisory_lock
    // together with the workflow engine in a future multi-pod coordination pass.
    {
        let reaper_state = Arc::clone(&state);
        let reaper_interval_secs = process_setting(&env, &settings::REAPER_INTERVAL_SECS);
        tokio::spawn(async move {
            info!(
                interval_secs = reaper_interval_secs,
                "Ephemeral channel reaper started"
            );
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(reaper_interval_secs)).await;

                let expired = match reaper_state
                    .db
                    .reap_expired_ephemeral_channels(Scope::Fleet)
                    .await
                {
                    Ok(ids) => ids,
                    Err(e) => {
                        error!("Ephemeral reaper tick failed: {e}");
                        continue;
                    }
                };

                if expired.is_empty() {
                    continue;
                }

                info!(count = expired.len(), "Ephemeral reaper archived channels");

                for channel in &expired {
                    // Per-row tenant: the reaper crosses communities, so each
                    // archived channel carries its own server-resolved
                    // `(community, host)` from the DB RETURNING. Build the
                    // `TenantContext` from that row — never a default tenant.
                    let tenant = buzz_core::tenant::TenantContext::resolved(
                        channel.community_id,
                        channel.host.clone(),
                    );
                    let channel_id = channel.channel_id;
                    // Emit a system message so members see why the channel was archived.
                    if let Err(e) = buzz_relay::handlers::side_effects::emit_system_message(
                        &tenant,
                        &reaper_state,
                        channel_id,
                        serde_json::json!({ "type": "channel_auto_archived" }),
                        chrono::Utc::now(),
                    )
                    .await
                    {
                        error!(channel = %channel_id, "reaper system message failed: {e}");
                    }

                    // Update NIP-29 discovery events so clients see the archived state.
                    if let Err(e) = buzz_relay::handlers::side_effects::emit_group_discovery_events(
                        &tenant,
                        &reaper_state,
                        channel_id,
                    )
                    .await
                    {
                        error!(channel = %channel_id, "reaper discovery update failed: {e}");
                    }

                    // Close live subscriptions so connected clients drop the
                    // archived channel immediately (CLOSED is in the client's
                    // drop-set → no reconnect storm). Offline clients are caught
                    // by the archived=true skip in discover_channels on reconnect.
                    buzz_relay::handlers::side_effects::evict_all_channel_subscriptions(
                        &tenant,
                        &reaper_state,
                        channel_id,
                    )
                    .await;
                }
            }
        });
    }

    // NIP-PL matcher and worker are enabled as one unit behind the explicit
    // deployment opt-in. The gateway URL alone never enables push.
    let push_workers = if state.config.push_enabled {
        let matcher = tokio::spawn(buzz_relay::push_runtime::run_matcher(Arc::clone(&state)));
        let delivery = tokio::spawn(buzz_relay::push_runtime::run_delivery_worker(Arc::clone(
            &state,
        )));
        info!("NIP-PL push matcher and delivery worker started");
        Some((matcher, delivery))
    } else {
        info!("NIP-PL push disabled by BUZZ_PUSH_ENABLED");
        None
    };

    // Registration cleanup is independent of configured routes. Delivery is
    // opt-in, while accepted events populate the outbox transactionally.
    tokio::spawn(buzz_relay::operator_listener::run_reaper(Arc::clone(
        &state,
    )));
    if !state.config.operator_listener_delivery_urls.is_empty() {
        tokio::spawn(buzz_relay::operator_listener::run_delivery_worker(
            Arc::clone(&state),
        ));
        info!(
            listeners = state.config.operator_listener_delivery_urls.len(),
            "operator-listener mention delivery worker started"
        );
    } else {
        info!("operator-listener mention delivery disabled by BUZZ_OPERATOR_LISTENERS");
    }
    info!("operator-listener registration cleanup started");

    if let Some(url) = state.config.storage_usage_delivery_url.clone() {
        tokio::spawn(buzz_relay::storage_usage_delivery::run_delivery_worker(
            Arc::clone(&state),
            url,
        ));
        info!("storage-usage delivery worker started");
    }

    if let Some((indexer, pool)) = search_indexer {
        let gauges = indexer.queue_gauges();
        tokio::spawn(indexer.run());
        info!("search indexer started");
        tokio::spawn(sample_search_outbox(pool.search_outbox_store(), gauges));
    }

    // Outbox workers share one stop signal and one drain deadline: shutdown
    // cancels `outbox_shutdown` however `serve` ends, then joins every handle
    // in `outbox_workers` by one deadline. A worker added later pushes its
    // handle here and is stopped and joined with the rest.
    let outbox_shutdown = CancellationToken::new();
    let mut outbox_workers: Vec<(&'static str, tokio::task::JoinHandle<()>)> = Vec::new();

    // Admin delivery worker: drives the generic outbox items that finalizing an
    // enforcement queues (tombstones and notices). Items are leased in the
    // database, so any number of pods may run it. Delivery is at least once:
    // a delivery stores each event once (the same id on every retry), but a
    // worker that stores and publishes and then loses its finish write is
    // retried, and the retry publishes again, so live fan-out and DM dispatch
    // are retryable and clients dedupe by event id. On shutdown the items it
    // has not started are released without spending an attempt.
    outbox_workers.push((
        "admin outbox worker",
        tokio::spawn(
            buzz_relay::handlers::admin_outbox_worker::worker(&state).run(outbox_shutdown.clone()),
        ),
    ));
    info!("Admin outbox delivery worker started");

    // Relays that predate the generic outbox queued deliveries in
    // `relay_admin_outbox`, and may still do so during a rolling deploy. Drain
    // what is left there until a later release drops the table.
    outbox_workers.push((
        "legacy admin outbox drain",
        tokio::spawn(buzz_relay::handlers::admin_outbox_worker::run_legacy_drain(
            Arc::clone(&state),
            outbox_shutdown.clone(),
        )),
    ));
    info!("Legacy admin outbox drain started");

    // Action recovery worker: re-drives stranded relay_admin_actions rows whose
    // action lease expired before the enforcement state machine completed.
    // Crash safety: a process that died between claim and finalization leaves
    // an action in pending/enforcing; this worker resumes from the persisted
    // step_marker state without re-running the mutation.
    {
        let action_state = Arc::clone(&state);
        tokio::spawn(
            async move { buzz_relay::handlers::admin_action_worker::run(action_state).await },
        );
        info!("Admin action recovery worker started");
    }

    // NIP-ER due items: each stored reminder queued a `reminder.due` outbox item,
    // and the worker is the only code that claims and publishes a reminder. The
    // scan below queues an item for the pending reminders stored before relays
    // queued them, which it finds with a cursor so rows that stay undelivered
    // cannot fill every batch. It stays until those are backfilled.
    let scheduler_interval_secs =
        process_setting(&env, &settings::REMINDER_SCHEDULER_INTERVAL_SECS);
    let scheduler_batch_limit = process_setting(&env, &settings::REMINDER_SCHEDULER_BATCH_LIMIT);
    outbox_workers.push((
        "reminder worker",
        tokio::spawn(buzz_relay::handlers::reminder_delivery::run_worker(
            Arc::clone(&state),
            outbox_shutdown.clone(),
            scheduler_batch_limit,
            scheduler_interval_secs,
        )),
    ));
    {
        let scheduler_state = Arc::clone(&state);
        let scheduler_shutdown = outbox_shutdown.clone();
        outbox_workers.push((
            "reminder scan",
            tokio::spawn(async move {
                info!(
                    interval_secs = scheduler_interval_secs,
                    batch_limit = scheduler_batch_limit,
                    "NIP-ER reminder scan started"
                );
                let mut cursor = None;
                loop {
                    tokio::select! {
                        () = scheduler_shutdown.cancelled() => break,
                        () = tokio::time::sleep(std::time::Duration::from_secs(
                            scheduler_interval_secs,
                        )) => {}
                    }
                    match buzz_relay::handlers::reminder_delivery::scan_pass(
                        &scheduler_state,
                        chrono::Utc::now().timestamp(),
                        scheduler_batch_limit,
                        cursor.as_ref(),
                    )
                    .await
                    {
                        Ok(next) => cursor = next,
                        Err(e) => error!("Reminder scan pass failed: {e}"),
                    }
                }
            }),
        ));
    }

    // NIP-SL: release due schedules and publish cancellation statuses only when
    // this process meets Send Later's process-level prerequisites (configured
    // NIP-11 self key). When NIP-FI evaluates, also keep a per-process
    // storage-clock calibration anchor refreshed every 60 s so session
    // admission times stay frozen (<= 70 ms bias) as sessions age.
    if state.config.nip_fi.mode.evaluates() {
        state.refresh_storage_clock_anchor().await;
        let cal_state = Arc::clone(&state);
        tokio::spawn(async move {
            let cancel = cal_state.scheduled_release_cancel.clone();
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(std::time::Duration::from_secs(60)) => {
                        cal_state.refresh_storage_clock_anchor().await;
                    }
                }
            }
        });
    }
    let scheduled_release_worker =
        if buzz_relay::handlers::scheduled_release::relay_can_run_send_later(&state) {
            Some(tokio::spawn(buzz_relay::handlers::scheduled_release::run(
                Arc::clone(&state),
            )))
        } else {
            info!("NIP-SL scheduled release loop not started (missing relay_private_key or NIP-FI deferred actions disabled)");
            None
        };

    // The per-user mentions index: applies the outbox items event writers
    // queue. Off until `BUZZ_USER_MENTIONS_INDEX` is set, because this worker
    // is the only writer of the table. When on, every pod runs it; a claim
    // leases an item to one worker. The worker task activates the index first
    // (a durable marker that makes every process queue items) and stays idle
    // until that commits; serving never waits for it.
    if state.config.user_mentions_index {
        outbox_workers.push((
            "user mentions worker",
            buzz_relay::user_mentions_index::spawn(&state.db, outbox_shutdown.clone()).await,
        ));
    } else {
        info!("User mentions index worker not started (BUZZ_USER_MENTIONS_INDEX is off)");
    }

    // NIP-AR Sync: a possible loss on the Redis link resyncs every sync.
    tokio::spawn(buzz_relay::handlers::artifact_sync::watch_link(Arc::clone(
        &state,
    )));

    // Multi-node fan-out: deliver events other relay instances published to
    // Redis to local WS subscribers (see `handlers::multinode_fanout`).
    buzz_relay::handlers::multinode_fanout::spawn(
        Arc::clone(&state),
        state.pubsub.subscribe_local(),
    );

    // Cross-pod cache-invalidation consumer: receive cache-key drops from Redis
    // pub/sub (published by other relay instances when membership/visibility
    // changes) and apply the matching local moka drop. Uses the `*_local` drop
    // variants so a received drop is never re-published.
    {
        let state_for_cache = Arc::clone(&state);
        let mut rx = state_for_cache.pubsub.subscribe_cache_invalidations();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(scoped) => {
                        // The Redis topic carries the originating community,
                        // and the local moka keys carry that same label. Apply
                        // only the matching tenant-local drop; a mutation in A
                        // must not flush B's derived state.
                        state_for_cache
                            .apply_cache_invalidation(scoped.community_id, scoped.invalidation);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        metrics::counter!("buzz_cache_invalidation_lag_total").increment(n);
                        tracing::warn!("Cache-invalidation consumer lagged by {n} messages");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        tracing::error!("Cache-invalidation broadcast channel closed");
                        break;
                    }
                }
            }
        });
    }

    // Durable lifecycle backstop: Redis pub/sub cannot deliver to a pod that was
    // offline. Periodically revalidate only communities with local live sockets
    // so missed archive commands still converge without a global DB scan.
    {
        let lifecycle_state = Arc::clone(&state);
        let interval_secs = process_setting(&env, &settings::COMMUNITY_REVALIDATE_INTERVAL_SECS);
        let cancel = lifecycle_state.community_revalidator_cancel.clone();
        tokio::spawn(run_community_revalidator(
            lifecycle_state,
            std::time::Duration::from_secs(interval_secs),
            cancel,
        ));
    }

    // Per-pod dependency diagnostics runtime: one seam starts the dependency
    // sampler and its independent completion-epoch republisher together.
    {
        let diagnostics_state = Arc::clone(&state);
        buzz_relay::readiness::start_dependency_sampler_and_completion_publisher(
            diagnostics_state,
            dependency_sample_completion_republish_interval,
        );
    }

    // Cross-pod connection-control consumer: receive disconnect commands from
    // Redis pub/sub (published by the pod that recorded a ban) and close any
    // matching local sockets. A member's live connections may land on any pod,
    // so this is how a ban reaches sockets the banning pod does not hold. The DB
    // ban row is the durable backstop; even a dropped command still refuses the
    // banned member's next auth attempt at the auth seam.
    {
        let rx = state.pubsub.subscribe_conn_control();
        tokio::spawn(Arc::clone(&state).run_conn_control_consumer(rx));
    }

    // NIP-FI deny restoration + cross-pod consumer.  One task owns both: it
    // keeps admission closed until the deny map is restored from Postgres for
    // the current subscription, applies remote deny entries (same max(until)
    // rule, closing matching sessions), and restores again after any lost
    // subscription or lag.  See `run_nip_fi_disconnect_consumer`.
    {
        let sources = buzz_relay::api::nip_fi::restore_sources(
            state.db.clone(),
            state.config.nip_fi.mode,
            state.config.nip_fi.accept_shadow_disconnects,
        );
        tokio::spawn(buzz_relay::api::nip_fi::run_nip_fi_disconnect_consumer(
            Arc::clone(&state),
            nip_fi_disconnect_rx,
            nip_fi_subscription,
            sources,
        ));
    }

    // Backstop for a missed virtual revocation: rescan sockets against the
    // shared grant table. Trust itself is read per request, never from here.
    tokio::spawn(buzz_relay::nip_fi_virtual_trust::run_virtual_trust_poller(
        Arc::clone(&state),
        jwks_refresh_cancel.child_token(),
    ));

    if state.config.nip_fi.mode.evaluates() {
        tokio::spawn(buzz_relay::nip_fi_store::run_nip_fi_store_pruner(
            state.db.clone(),
            buzz_db::scheduled_send::deferred_disconnect_modes(
                state.config.nip_fi.mode.enforces()
                    && state.config.nip_fi.accept_shadow_disconnects,
            ),
            jwks_refresh_cancel.child_token(),
        ));
    }

    // Data backfills (docs/data-backfills.md). Registration and, in automatic
    // mode, the readiness gate are settled before the health listener binds,
    // so a required backfill never has a ready interval.
    let backfill_cancel = CancellationToken::new();
    let backfill_worker = {
        let backfills = buzz_relay::backfill::Backfills::prepare(
            &state.db,
            Arc::clone(&state.backfills),
            Arc::clone(&state.backfills_incomplete),
        )
        .await
        .map_err(|e| {
            error!("Backfill startup failed: {e:#}");
            anyhow::anyhow!("Backfill startup failed: {e:#}")
        })?;
        tokio::spawn(backfills.run(backfill_cancel.child_token()))
    };

    let router = build_router(Arc::clone(&state));
    let health_router = build_health_router(Arc::clone(&state));

    // Pool metrics: periodic background task polling DB pool stats and probing
    // the shared Redis command connection.
    {
        let pool_state = Arc::clone(&state);
        let interval_secs = process_setting(&env, &settings::POOL_METRICS_INTERVAL_SECS);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
            loop {
                interval.tick().await;
                let db_stats = pool_state.db.pool_stats();
                let read_stats = pool_state.db.read_pool_stats();
                relay_metrics::record_db_pool_metrics(relay_metrics::DbPoolMetricsInput {
                    writer: db_stats,
                    reader: read_stats,
                    audit: audit_metrics_log
                        .as_ref()
                        .map(buzz_db::AuditLog::pool_stats),
                    search: search_metrics_store.pool_stats(),
                    search_primary: search_metrics_store.primary_pool_stats(),
                    search_indexer: search_indexer_metrics_pool
                        .as_ref()
                        .map(buzz_db::SearchIndexerPool::pool_stats),
                });
                pool_state.db.refresh_pool_waiter_metrics();

                if read_stats.is_some() {
                    // Fence observability: 1 when replica routing is
                    // eligible, and the verified-freshness lag in seconds.
                    // Closed/stale fence reports open=0 with lag untouched.
                    match pool_state.db.fence().verified_through() {
                        Some(fence_ts) => {
                            let lag = (chrono::Utc::now() - fence_ts).num_seconds();
                            metrics::gauge!("buzz_db_replica_fence_open").set(1.0);
                            metrics::gauge!("buzz_db_replica_fence_lag_seconds").set(lag as f64);
                        }
                        None => {
                            metrics::gauge!("buzz_db_replica_fence_open").set(0.0);
                        }
                    }
                    // Probe liveness, ungated by staleness: how long since
                    // the probe last committed a heartbeat token.
                    if let Some(age) = pool_state.db.fence().heartbeat_age() {
                        metrics::gauge!("buzz_db_replica_heartbeat_age_seconds")
                            .set(age.as_secs_f64());
                    }
                }

                relay_metrics::probe_redis_command_connection(&pool_state.redis_pool).await;

                let deletion_store = pool_state.db.deletion_store();
                match deletion_store.reap_expired_serving_write_leases(1000).await {
                    Ok(reaped) => metrics::counter!("buzz_deletion_serving_leases_reaped_total")
                        .increment(reaped),
                    Err(error) => tracing::warn!(%error, "serving-lease reaper failed"),
                }
                match deletion_store.serving_lease_stats().await {
                    Ok(stats) => {
                        metrics::gauge!("buzz_deletion_serving_leases_active")
                            .set(stats.active as f64);
                        metrics::gauge!("buzz_deletion_serving_leases_expired")
                            .set(stats.expired as f64);
                        metrics::gauge!("buzz_deletion_serving_leases_dead_tuples")
                            .set(stats.dead_tuples as f64);
                    }
                    Err(error) => tracing::warn!(%error, "serving-lease metrics failed"),
                }
            }
        });
    }

    // Usage metrics: periodic background task.
    //
    // In-memory gauges (ws_connections, subscriptions, users_online) are
    // snapshotted from live in-memory state, which avoids inc/dec drift. The
    // relay runs no usage aggregate queries against the database.
    //
    // Multi-pod semantics:
    //   Storage:   leader-only; dashboards must filter by
    //              buzz_usage_poller_is_leader == 1 before aggregating.
    //   In-memory: each pod exports its partition → dashboard uses sum().
    {
        let usage_state = Arc::clone(&state);
        let interval_secs = usage_interval_secs;
        let mut leader = None;
        // Resolved once, so a bad value warns once rather than every tick.
        let storage_metrics = process_setting(&env, &settings::STORAGE_METRICS);
        tokio::spawn(async move {
            // Jitter the first tick by a random fraction of the interval so
            // that a rolling deploy with N pods doesn't hammer the DB
            // simultaneously at boot. Each pod picks a start delay in
            // [0, interval_secs) using true per-process randomness (PID-derived
            // seeds are unsafe in containers where the relay is typically PID 1
            // in every pod, which would make all pods compute the same delay).
            let jitter_secs = rand::random::<u64>() % interval_secs;
            tokio::time::sleep(std::time::Duration::from_secs(jitter_secs)).await;

            let mut interval = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
            // Skip a tick rather than scheduling a burst of catch-up ticks if
            // the system falls behind (e.g. the previous tick took > interval).
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if let Err(e) =
                    run_usage_metrics_tick(&usage_state, &mut leader, storage_metrics).await
                {
                    error!(error = %e, "Usage metrics tick failed — skipping");
                }
                metrics::gauge!("buzz_usage_poller_is_leader").set(if leader.is_some() {
                    1.0
                } else {
                    0.0
                });
            }
        });
    }

    // Whatever ends `serve`, an error included, the workers stop and drain
    // below; its result is returned last.
    let served = serve(
        router,
        health_router,
        Arc::clone(&state),
        jwks_refresh_cancel,
        jwks_refresh_handle,
        backfill_cancel.clone(),
    )
    .await;
    outbox_shutdown.cancel();
    let outbox_drain_deadline = tokio::time::Instant::now() + OUTBOX_DRAIN_TIMEOUT;
    state.push_cancel.cancel();
    state.scheduled_release_cancel.cancel();
    state.db.cancel_push_enqueue();
    state.db.join_push_enqueue().await;
    if let Some((matcher, delivery)) = push_workers {
        for result in [matcher.await, delivery.await] {
            if let Err(error) = result {
                tracing::warn!(%error, "push worker failed during shutdown");
            }
        }
    }
    // Each worker releases the items it has not started and finishes the rest
    // before their leases end. Join them all by the one deadline; a worker
    // still running at it is aborted, and its leases expire on their own.
    join_workers(outbox_workers, outbox_drain_deadline).await;
    if let Some(handle) = scheduled_release_worker {
        match tokio::time::timeout(std::time::Duration::from_secs(10), handle).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "scheduled release worker failed during shutdown");
            }
            Err(_) => {
                tracing::warn!("scheduled release worker timed out during shutdown");
            }
        }
    }
    // Nothing is being stored any more. Write the activity rows still held
    // in memory, so a restart does not leave them to be rebuilt on read.
    if !buzz_db::activity::flush_pending(ACTIVITY_FLUSH_TIMEOUT).await {
        tracing::warn!("activity rows still unwritten at shutdown");
    }
    state.community_revalidator_cancel.cancel();
    concurrency_limits_cancel.cancel();
    // The shutdown handler cancelled the backfill worker when draining
    // began (this covers any other exit path); wait for it to give its
    // claim back so another relay takes over at once.
    backfill_cancel.cancel();
    match tokio::time::timeout(std::time::Duration::from_secs(5), backfill_worker).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "backfill worker ended abnormally"),
        Err(_) => tracing::warn!("backfill worker did not stop within 5s"),
    }
    state.dependency_sampler_cancel.cancel();
    state.dependency_completion_publisher_cancel.cancel();

    // Signal the audit worker to stop accepting, flush buffered entries, and
    // exit. Uses a CancellationToken so it works regardless of how many
    // Arc<AppState> clones are still alive in background tasks.
    audit_shutdown
        .drain(std::time::Duration::from_secs(5))
        .await;

    // Last of the drains, and bounded: LaunchDarkly's final analytics flush.
    feature_flags.close().await;

    // Flush pending OTEL spans before exit.
    if let telemetry::TracerInit::Enabled(tp) = tracer_init {
        if let Err(e) = tp.shutdown() {
            tracing::warn!(error = %e, "OTEL tracer provider shutdown error");
        }
    }

    served
}

/// Cadence state after a failed JWKS refresh (no live snapshot exists).
///
/// Recovery is urgent once the relay is failing closed, so the issuer drops
/// to the cold fast-retry cadence regardless of prior warm state: a previously
/// warm issuer resets to 5 s; an already-cold issuer doubles its backoff,
/// capped at 300 s.
///
/// Returns `(new_warmed, new_backoff_secs, retry_secs)`; `new_warmed` is
/// always `false`.
fn jwks_next_retry_after_failed_refresh(
    was_warmed: bool,
    current_backoff_secs: u64,
) -> (bool, u64, u64) {
    if was_warmed {
        (false, 5, 5)
    } else {
        let new_backoff = (current_backoff_secs * 2).min(300);
        (false, new_backoff, new_backoff)
    }
}

/// Supervisor for [`nip_fi_jwks_refresh_loop`]: restarts the loop with
/// exponential backoff (1 s → 60 s) if it panics, so a single bad refresh
/// cannot permanently disable JWKS recovery. The first run is seeded from
/// the startup warm results; every restart seeds all issuers cold, because
/// the warm state captured at startup may be stale and a cold issuer's 5 s
/// fast retry is the safe choice (a still-warm issuer costs one extra fetch
/// before returning to its interval). Clean cancellation terminates both the
/// loop and this supervisor.
async fn run_jwks_refresh_supervisor<F, Fut>(
    // `(issuer_id, interval_seconds, warmed_at_startup)`, one per issuer.
    mut issuers: Vec<(String, u64, bool)>,
    fetch: F,
    cancel: CancellationToken,
) where
    F: FnMut(&str) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    let mut restart_backoff_secs: u64 = 1;
    loop {
        let worker = tokio::spawn(nip_fi_jwks_refresh_loop(
            issuers.clone(),
            fetch.clone(),
            cancel.clone(),
        ));
        match worker.await {
            Ok(()) => return,
            Err(join_err) => {
                tracing::error!(
                    error = %join_err,
                    retry_secs = restart_backoff_secs,
                    "NIP-FI: JWKS refresh worker exited unexpectedly — restarting"
                );
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(restart_backoff_secs)) => {}
                }
                restart_backoff_secs = (restart_backoff_secs * 2).min(60);
                for (_, _, warmed) in &mut issuers {
                    *warmed = false;
                }
            }
        }
    }
}

fn log_discovery_repair_result(
    lookback_hours: i64,
    result: anyhow::Result<buzz_relay::handlers::side_effects::ReconcileSummary>,
) {
    match result {
        Ok(summary) => info!(
            count = summary.repaired,
            failed = summary.failed,
            lookback_hours,
            status = if lookback_hours <= 0 {
                "disabled"
            } else {
                "completed"
            },
            "missing channel discovery startup repair finished"
        ),
        Err(error) => warn!(
            %error,
            lookback_hours,
            "missing channel discovery startup repair failed"
        ),
    }
}

#[cfg(test)]
mod env_filter_tests {
    use super::log_filter;
    use buzz_relay::telemetry::{otel_filter, DirectiveFilter};
    use std::io;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::{fmt, prelude::*, Registry};

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// What `emit` logs through a layer that uses `filter`.
    fn logged(filter: DirectiveFilter<Registry>, emit: impl FnOnce()) -> String {
        let captured = Captured::default();
        let writer = captured.clone();
        let layer = fmt::layer()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .with_filter(filter);
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), emit);
        let bytes = captured.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn discovery_repair_lookback_has_no_upper_bound() {
        assert_eq!(
            buzz_relay::handlers::discovery_repair::lookback(24 * 400),
            chrono::Duration::days(400)
        );
        assert_eq!(
            buzz_relay::handlers::discovery_repair::lookback(i64::MAX),
            chrono::Duration::MAX
        );
    }

    #[test]
    fn discovery_repair_logs_invalid_settings_and_every_result() {
        for (raw, expected, warning) in [
            (None, 72, false),
            (Some("336"), 336, false),
            (Some("0"), 0, false),
            (Some("-1"), -1, false),
            (Some("999999"), 999_999, false),
            (Some("9223372036854775807"), i64::MAX, false),
            (Some("336h"), 72, true),
            (Some(""), 72, true),
            (Some(" 72"), 72, true),
            (Some("9223372036854775808"), 72, true),
        ] {
            let logs = logged(log_filter(None), || {
                let value = raw.map(str::to_owned).ok_or(std::env::VarError::NotPresent);
                assert_eq!(
                    buzz_relay::handlers::discovery_repair::lookback_hours_from_env(value),
                    expected
                );
            });
            assert_eq!(
                logs.contains("invalid discovery repair lookback"),
                warning,
                "{raw:?}: {logs}"
            );
        }
        for hours in [0, -1, 72, 336] {
            let logs = logged(log_filter(None), || {
                super::log_discovery_repair_result(hours, Ok(Default::default()));
            });
            assert!(
                logs.contains("count=0") && logs.contains("failed=0"),
                "{logs}"
            );
            assert!(logs.contains(&format!("lookback_hours={hours}")), "{logs}");
            assert!(
                logs.contains(if hours <= 0 { "disabled" } else { "completed" }),
                "{logs}"
            );
        }
        let logs = logged(log_filter(None), || {
            super::log_discovery_repair_result(336, Err(anyhow::anyhow!("synthetic failure")));
        });
        assert!(
            logs.contains("synthetic failure") && logs.contains("lookback_hours=336"),
            "{logs}"
        );
    }

    fn info_from_relay_and_datastore() {
        tracing::info!(target: "buzz_relay", "relay-info");
        tracing::info!(target: "buzz_datastore", "datastore-info");
    }

    #[test]
    fn unset_enables_datastore_only_for_otel_filter() {
        let logs = logged(log_filter(None), info_from_relay_and_datastore);
        assert!(
            logs.contains("relay-info") && !logs.contains("datastore-info"),
            "{logs}"
        );
        let otel = logged(otel_filter(None), info_from_relay_and_datastore);
        assert!(
            otel.contains("relay-info") && otel.contains("datastore-info"),
            "{otel}"
        );
        let access = logged(otel_filter(None), || {
            tracing::warn!(target: "buzz_relay::access", "access-warn");
        });
        assert!(access.is_empty(), "{access}");
    }

    #[test]
    fn withheld_agent_mentions_log_under_default_filters() {
        let example =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../.env.example"))
                .unwrap();
        let example = example
            .lines()
            .find_map(|line| line.strip_prefix("RUST_LOG="))
            .unwrap()
            .to_owned();
        for filter in [log_filter(None), log_filter(Some(&example))] {
            let logs = logged(filter, || {
                tracing::info!(target: buzz_workflow::AGENT_MENTIONS_LOG_TARGET, "withheld");
                tracing::info!(target: "buzz_workflow::executor", "workflow-noise");
            });
            assert!(
                logs.contains("withheld") && !logs.contains("workflow-noise"),
                "{logs}"
            );
        }
    }

    /// Without `RUST_LOG`, warnings and errors from the workspace crates the
    /// relay runs in-process are logged (a failing workflow run, a cron claim
    /// failure), while their info-level detail, dependencies, and per-query
    /// datastore spans stay quiet.
    #[test]
    fn unset_logs_in_process_crate_warnings_and_errors() {
        const IN_PROCESS: [&str; 7] = [
            "buzz_audit",
            "buzz_auth",
            "buzz_db::store",
            "buzz_media",
            "buzz_pubsub",
            "buzz_workflow",
            "buzz_workflow::executor",
        ];
        const SILENT: [&str; 3] = ["buzz_datastore", "sqlx::query", "tower_http::trace"];
        // `tracing` targets must be literals, so emit each target explicitly.
        let logs = logged(log_filter(None), || {
            tracing::info!(target: "buzz_relay", "m buzz_relay info");
            tracing::info!(target: "buzz_relay_mesh", "m buzz_relay_mesh info");
            tracing::error!(target: "buzz_audit", "m buzz_audit error");
            tracing::warn!(target: "buzz_audit", "m buzz_audit warn");
            tracing::info!(target: "buzz_audit", "m buzz_audit info");
            tracing::error!(target: "buzz_auth", "m buzz_auth error");
            tracing::warn!(target: "buzz_auth", "m buzz_auth warn");
            tracing::info!(target: "buzz_auth", "m buzz_auth info");
            tracing::error!(target: "buzz_db::store", "m buzz_db::store error");
            tracing::warn!(target: "buzz_db::store", "m buzz_db::store warn");
            tracing::info!(target: "buzz_db::store", "m buzz_db::store info");
            tracing::error!(target: "buzz_media", "m buzz_media error");
            tracing::warn!(target: "buzz_media", "m buzz_media warn");
            tracing::info!(target: "buzz_media", "m buzz_media info");
            tracing::error!(target: "buzz_pubsub", "m buzz_pubsub error");
            tracing::warn!(target: "buzz_pubsub", "m buzz_pubsub warn");
            tracing::info!(target: "buzz_pubsub", "m buzz_pubsub info");
            tracing::error!(target: "buzz_workflow", "m buzz_workflow error");
            tracing::warn!(target: "buzz_workflow", "m buzz_workflow warn");
            tracing::info!(target: "buzz_workflow", "m buzz_workflow info");
            tracing::error!(target: "buzz_workflow::executor", "m buzz_workflow::executor error");
            tracing::warn!(target: "buzz_workflow::executor", "m buzz_workflow::executor warn");
            tracing::info!(target: "buzz_workflow::executor", "m buzz_workflow::executor info");
            tracing::error!(target: "buzz_datastore", "m buzz_datastore error");
            tracing::error!(target: "sqlx::query", "m sqlx::query error");
            tracing::error!(target: "tower_http::trace", "m tower_http::trace error");
        });
        let has = |marker: &str| {
            logs.lines()
                .any(|line| line.ends_with(&format!("m {marker}")))
        };
        assert!(has("buzz_relay info"), "{logs}");
        assert!(has("buzz_relay_mesh info"), "{logs}");
        for target in IN_PROCESS {
            assert!(has(&format!("{target} error")), "{target} error: {logs}");
            assert!(has(&format!("{target} warn")), "{target} warn: {logs}");
            assert!(!has(&format!("{target} info")), "{target} info: {logs}");
        }
        for target in SILENT {
            assert!(!has(&format!("{target} error")), "{target}: {logs}");
        }
    }

    #[test]
    fn buzz_search_logs_info_under_default_filters() {
        let example =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../.env.example"))
                .unwrap();
        let example = example
            .lines()
            .find_map(|line| line.strip_prefix("RUST_LOG="))
            .unwrap()
            .to_owned();
        for filter in [log_filter(None), log_filter(Some(&example))] {
            let logs = logged(filter, || {
                tracing::info!(target: "buzz_search::backend", "shadow-info");
                tracing::warn!(target: "buzz_search::indexer", "indexer-warn");
                tracing::debug!(target: "buzz_search::indexer", "indexer-debug");
            });
            assert!(
                logs.contains("shadow-info")
                    && logs.contains("indexer-warn")
                    && !logs.contains("indexer-debug"),
                "{logs}"
            );
        }
    }

    #[test]
    fn explicit_filters_replace_the_defaults() {
        let off = logged(
            otel_filter(Some("buzz_datastore=off")),
            info_from_relay_and_datastore,
        );
        assert!(
            !off.contains("relay-info") && !off.contains("datastore-info"),
            "{off}"
        );
        let debug = logged(otel_filter(Some("buzz_datastore=debug")), || {
            tracing::debug!(target: "buzz_datastore", "datastore-debug");
        });
        assert!(debug.contains("datastore-debug"), "{debug}");
        let warn = logged(log_filter(Some("warn")), || {
            tracing::info!(target: "buzz_relay", "relay-info");
            tracing::warn!(target: "buzz_relay", "relay-warn");
        });
        assert!(
            warn.contains("relay-warn") && !warn.contains("relay-info"),
            "{warn}"
        );
    }

    /// One event per target and level, each logged as `m <target> <level>`.
    macro_rules! emit_matrix {
        ($($target:literal),*) => {
            /// Every marker `emit_matrix_events` logs.
            const MATRIX: &[&str] = &[$(
                concat!("m ", $target, " error"),
                concat!("m ", $target, " warn"),
                concat!("m ", $target, " info"),
                concat!("m ", $target, " debug"),
                concat!("m ", $target, " trace"),
            )*];

            fn emit_matrix_events() {$(
                tracing::error!(target: $target, "{}", concat!("m ", $target, " error"));
                tracing::warn!(target: $target, "{}", concat!("m ", $target, " warn"));
                tracing::info!(target: $target, "{}", concat!("m ", $target, " info"));
                tracing::debug!(target: $target, "{}", concat!("m ", $target, " debug"));
                tracing::trace!(target: $target, "{}", concat!("m ", $target, " trace"));
            )*}
        };
    }

    emit_matrix!(
        "buzz_relay",
        "buzz_relay::state",
        "buzz_relayx",
        "buzz_datastore",
        "buzz_db::store",
        "sqlx"
    );

    /// Each directive list the fast path takes enables exactly the events
    /// `EnvFilter` would, at every level, for nested, sibling and unnamed
    /// targets. Lists the fast path declines go to `EnvFilter` itself.
    #[test]
    fn directive_filters_log_what_env_filter_logs() {
        for directives in [
            "warn",
            "trace",
            "off",
            "buzz_relay",
            "buzz_relay=",
            "buzz_relay=info",
            "buzz_relay=info,buzz_datastore=info",
            "buzz_relay=info,buzz_datastore=",
            "buzz_relay=debug,sqlx=warn",
            "info,buzz_relay=trace",
            "buzz_relay=off,info",
            "buzz_relay::state=trace,buzz_relay=warn",
            "buzz_relay=warn,buzz_relay::state=trace",
            "warn,buzz_relay=info,buzz_relay=debug",
            "buzz_relay=ERROR,buzz_datastore=Debug",
            "buzz_relay=info,buzz_db::store=DEBUG,off",
            "BUZZ_RELAY=info",
        ] {
            let enabled = |filter: DirectiveFilter<Registry>| {
                let logs = logged(filter, emit_matrix_events);
                MATRIX
                    .iter()
                    .filter(|marker| logs.lines().any(|line| line.ends_with(*marker)))
                    .copied()
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                enabled(buzz_relay::telemetry::directive_filter(directives)),
                enabled(Box::new(tracing_subscriber::EnvFilter::new(directives))),
                "{directives}"
            );
        }
    }

    /// A span directive still enables events only inside the named span, as
    /// `EnvFilter` does; `Targets` would read `[conn]` as a target name.
    #[test]
    fn span_directives_keep_env_filter_semantics() {
        let logs = logged(log_filter(Some("[conn]=debug")), || {
            tracing::debug!(target: "buzz_relay", "outside");
            let span = tracing::info_span!(target: "buzz_relay", "conn");
            let _entered = span.enter();
            tracing::debug!(target: "buzz_relay", "inside");
        });
        assert!(
            logs.contains("inside") && !logs.contains("outside"),
            "{logs}"
        );
    }
}

/// Warm NIP-FI JWKS snapshots for all configured issuers at startup.
///
/// Calls `source.get_snapshot(issuer)` for every configured issuer
/// concurrently, so one slow IdP cannot delay the others, and returns each
/// issuer's outcome (`true` = warmed) in `issuer_ids` order. On failure the
/// relay still starts and FI ingress denies with 503 until the background
/// loop delivers a snapshot.
///
/// Raw `iss` values are never logged (NIP-FI.md:777-779); only the
/// `issuer_index` diagnostic code appears in log output.
///
/// Extracted from `run_relay_main` for unit-testability.
/// [FI-TRACE-DEPENDENCY-FAIL-CLOSED]
async fn warm_nip_fi_jwks_snapshots<F: buzz_auth::JwksFetcher>(
    source: &buzz_auth::ProductionJwksSource<F>,
    issuer_ids: &[String],
) -> Vec<bool> {
    futures_util::future::join_all(
        issuer_ids
            .iter()
            .enumerate()
            .map(|(idx, issuer)| async move {
                let warmed = source.get_snapshot(issuer).await.is_some();
                // issuer_index is a non-identifying diagnostic code.
                // Raw `iss` is excluded from logs per NIP-FI.md:777-779.
                if warmed {
                    info!(issuer_index = idx, "NIP-FI: JWKS snapshot warmed");
                } else {
                    warn!(
                        issuer_index = idx,
                        "NIP-FI: JWKS warm failed — FI ingress will deny 503 until \
                 a snapshot lands; background refresh will retry"
                    );
                }
                warmed
            }),
    )
    .await
}

/// Background JWKS refresh loop for NIP-FI issuers.
///
/// Each issuer keeps its own `next_attempt_at`; the loop sleeps until the
/// earliest one and fetches every issuer that is due. The first attempt is
/// seeded from the startup warm result: one interval out for a warm issuer,
/// the 5 s fast retry for a cold one.
///
/// After a fetch, the next attempt is scheduled from the post-fetch instant
/// (pre-fetch scheduling would drift the interval backward by the fetch
/// latency on every cycle):
/// - success (`true`, a live snapshot exists): one full `interval_secs`;
/// - failure (`false`, no live snapshot — the relay is failing closed): the
///   fast cadence from [`jwks_next_retry_after_failed_refresh`].
///
/// Hard-deadline enforcement lives in the JWKS source itself; this loop only
/// decides when to try again.
///
/// Extracted from `run_relay_main` for unit-testability.  [FI-TRACE-DEPENDENCY-FAIL-CLOSED]
async fn nip_fi_jwks_refresh_loop<F, Fut>(
    // `(issuer_id, interval_seconds, warmed_at_startup)`, one per issuer.
    issuers: Vec<(String, u64, bool)>,
    // Async fetch callback: `issuer → true (live snapshot) / false (none)`.
    mut fetch: F,
    cancel: CancellationToken,
) where
    F: FnMut(&str) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let start = tokio::time::Instant::now();
    // `(issuer, interval_secs, backoff_secs, warmed, next_attempt_at)`
    let mut schedule: Vec<(String, u64, u64, bool, tokio::time::Instant)> = issuers
        .into_iter()
        .map(|(issuer, interval, warmed)| {
            let first = if warmed { interval } else { 5 };
            (
                issuer,
                interval,
                5,
                warmed,
                start + std::time::Duration::from_secs(first),
            )
        })
        .collect();

    loop {
        let next = schedule
            .iter()
            .map(|(_, _, _, _, next_attempt_at)| *next_attempt_at)
            .min()
            .unwrap_or_else(|| tokio::time::Instant::now() + std::time::Duration::from_secs(300));
        tokio::select! {
            _ = tokio::time::sleep_until(next) => {}
            _ = cancel.cancelled() => break,
        }
        let now = tokio::time::Instant::now();
        for (idx, (issuer, interval, backoff, warmed, next_attempt_at)) in
            schedule.iter_mut().enumerate()
        {
            if now < *next_attempt_at {
                continue;
            }
            // Shutdown must stay bounded: never start a fetch after cancel,
            // and drop an in-flight fetch the moment cancel fires.
            let fetched = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                ok = fetch(issuer) => ok,
            };
            let delay_secs = if fetched {
                *warmed = true;
                *interval
            } else {
                let (new_warmed, new_backoff, retry_secs) =
                    jwks_next_retry_after_failed_refresh(*warmed, *backoff);
                *warmed = new_warmed;
                *backoff = new_backoff;
                // issuer_index is a non-identifying diagnostic code.
                // Raw `iss` is excluded from logs per NIP-FI.md:777-779.
                warn!(
                    issuer_index = idx,
                    retry_secs, "NIP-FI: background JWKS refresh returned no snapshot"
                );
                retry_secs
            };
            *next_attempt_at =
                tokio::time::Instant::now() + std::time::Duration::from_secs(delay_secs);
        }
    }
}

async fn run_community_revalidator(
    state: Arc<AppState>,
    period: std::time::Duration,
    cancel: CancellationToken,
) {
    run_periodic_until_cancelled(period, cancel, || async {
        let closed = state.revalidate_live_communities().await;
        if closed > 0 {
            tracing::info!(
                closed,
                "closed sockets for inactive communities or required authentication policy"
            );
        }
    })
    .await;
}

async fn run_periodic_until_cancelled<Tick, TickFuture>(
    period: std::time::Duration,
    cancel: CancellationToken,
    mut tick: Tick,
) where
    Tick: FnMut() -> TickFuture,
    TickFuture: std::future::Future<Output = ()>,
{
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = interval.tick() => tick().await,
        }
    }
}

/// Bind all listeners and run with graceful shutdown.
///
/// ```text
/// ┌─────────────────────────────────────────────────────────┐
/// │  Listener 1: TCP BUZZ_BIND_ADDR:3000  (app router)   │
/// │  Listener 2: UDS BUZZ_UDS_PATH        (app, optional)│
/// │  Listener 3: TCP 0.0.0.0:8080           (health only)  │
/// │  Listener 4: TCP 0.0.0.0:9102           (metrics, via  │
/// │              PrometheusBuilder — already bound)         │
/// │                                                         │
/// │  SIGTERM → shutting_down=true → readiness 503           │
/// │         → graceful drain (30s) → exit                   │
/// └─────────────────────────────────────────────────────────┘
/// ```
///
/// ## Shutdown budget
///
/// The full teardown, measured from SIGTERM, is bounded as follows:
///
/// 1. `5s` grace. Readiness returns 503 immediately, then the process
///    sleeps 5 seconds so Kubernetes stops routing new traffic before any
///    listener closes.
/// 2. `GRACEFUL_DRAIN_TIMEOUT` (`30s`) hard drain. Started at the end of the
///    grace, this backstops the whole drain and force-exits the process if
///    exceeded. It bounds everything after the grace, not the grace itself.
///
/// Each socket's teardown after the grace runs in stages, each with its own
/// budget:
///
/// - up to 20s jitter before the relay sends its restart Close
///   ([`buzz_relay::config::MAX_DRAIN_JITTER_MS`]);
/// - up to 5s for the writer to acknowledge sending that Close
///   (`RESTART_CLOSE_ACK_TIMEOUT` in `state.rs`). If the acknowledgement
///   times out, the connection is cancelled and its teardown can spend a
///   separate 1s flushing the terminal frame (`WS_TERMINAL_FLUSH_TIMEOUT` in
///   `connection.rs`);
/// - up to 1s waiting for the client's Close reply (the same constant). This
///   wait starts only once the reader has returned and the writer has joined.
///
/// These are stage budgets, not a guaranteed per-socket total: after a
/// successful acknowledgement nothing cancels the reader, so a silent peer
/// does not go straight into the peer wait. The 30s hard drain is what bounds
/// every socket. The configured process shutdown budget, from SIGTERM to
/// forced exit, is 5s + 30s = 35s, which fits within the chart's
/// `terminationGracePeriodSeconds: 60` (`deploy/charts/buzz/values.yaml`).
/// That leaves headroom but assumes no `preStop` hook adds further delay.
/// With jitter off (`BUZZ_DRAIN_JITTER_MS=0`, the default), `drain_all()`
/// queues every restart Close right after the grace and cancels the
/// connections immediately, without waiting for any acknowledgement. The
/// terminal-flush and peer-wait budgets then apply only to sockets whose
/// teardown reaches those stages.
const GRACEFUL_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long shutdown waits for the activity rows still in memory to be
/// written, once serving has stopped. A write is retried every 25 ms, eight
/// times, so this covers every retry with room for a slow database. It runs
/// after the drain above, inside the grace period's headroom.
const ACTIVITY_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

async fn serve(
    router: axum::Router,
    health_router: axum::Router,
    state: Arc<AppState>,
    jwks_refresh_cancel: CancellationToken,
    jwks_refresh_handle: Option<tokio::task::JoinHandle<()>>,
    shutdown_backfills: CancellationToken,
) -> anyhow::Result<()> {
    let config = &state.config;

    let step = StepTimer::start(StartupStep::HealthBind);
    let health_listener = tokio::net::TcpListener::bind(("0.0.0.0", config.health_port))
        .await
        .map_err(|e| anyhow::anyhow!("Failed to bind health port {}: {e}", config.health_port))?;
    step.finish();
    info!(port = config.health_port, "Health probe listener started");
    tokio::spawn(async move {
        axum::serve(health_listener, health_router).await.ok();
    });

    let (shutdown_tx, _) = tokio::sync::watch::channel(false);
    let shutdown_state = Arc::clone(&state);
    let drain_conn_manager = Arc::clone(&state.conn_manager);
    let drain_jitter_ms = state.config.drain_jitter_ms;
    let tx = shutdown_tx.clone();
    // TODO(coverage): `serve`'s shutdown wiring has no automated test. The
    // jittered drain helper (`ConnectionManager::drain_all_jittered`) is
    // covered in `state.rs`, but coverage of the helper is not coverage of
    // its use here: the three wiring facts below are currently unguarded, and
    // mutating any one of them leaves the suite green.
    //   1. Jitter dispatch: `drain_jitter_ms == 0` must pick `drain_all`, and
    //      a non-zero value must pick `drain_all_jittered(drain_jitter_ms)`.
    //      A mutant that inverts this condition ships jitter-off in prod.
    //   2. The shutdown handle must be awaited before the abort. Dropping the
    //      `shutdown_handle.await` (both the UDS and TCP-only return paths) is
    //      the exact shape of the previously shipped detached-timer bug,
    //      relocated from the helper to the call site: the runtime can exit
    //      before delayed closes flush, so no client sees a 1012.
    //   3. `shutdown_tx.send(true)` must reach every listener's
    //      `with_graceful_shutdown` future, on both the UDS and TCP-only paths.
    //
    // A focused test would refactor the drain/dispatch decision and the
    // listener-shutdown fan-out into a small seam that does not need a bound
    // socket or a real SIGTERM. One shape: extract the body of this spawned
    // task into a `run_graceful_shutdown(state, shutdown_tx)` fn parameterised
    // over a signal future and a clock, inject a fake `ConnectionManager`
    // (or a trait over `drain_all` / `drain_all_jittered`) that records which
    // path ran, drive it with `tokio::time` paused, and assert: (a) the right
    // drain path ran for jitter 0 vs non-zero, (b) the drain future completed
    // before the abort fired, and (c) each subscribed `watch` receiver
    // observed `true`. This keeps the test off real ports and off wall-clock
    // sleeps. Not implemented here. This comment records the plan only.
    let shutdown_handle = tokio::spawn(async move {
        shutdown_signal().await;
        shutdown_state.begin_shutdown();
        // Stop claiming and running backfill batches while the pod drains.
        // An in-flight batch rolls back.
        shutdown_backfills.cancel();
        info!("Shutdown signal received — readiness now returns 503");
        // 5s grace: let K8s stop routing new traffic before we close listeners.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        info!("Starting graceful drain (30s timeout)");
        let _ = tx.send(true);
        // Keep the original process-level backstop alive while listener and
        // upgraded-socket shutdown proceeds. The caller aborts it only after
        // Axum and the owned jitter drain have both completed.
        let hard_shutdown = tokio::spawn(async {
            tokio::time::sleep(GRACEFUL_DRAIN_TIMEOUT).await;
            tracing::error!("Drain timeout exceeded — forcing exit");
            std::process::exit(1);
        });
        let hard_shutdown_abort = hard_shutdown.abort_handle();
        // Stop accepting first, then close every live socket. Jitter off (the
        // default) uses the original synchronous all-at-once drain; jitter on
        // retains ownership of every delayed close until its 1012 frame has
        // been flushed and acknowledged (or its send loop cancelled).
        let closed = if drain_jitter_ms == 0 {
            drain_conn_manager.drain_all()
        } else {
            drain_conn_manager.drain_all_jittered(drain_jitter_ms).await
        };
        info!(
            connections = closed,
            jitter_ms = drain_jitter_ms,
            max_jitter_ms = MAX_DRAIN_JITTER_MS,
            "Signalled restart close to all live WebSocket connections"
        );
        hard_shutdown_abort
    });

    let step = StepTimer::start(StartupStep::ListenerBind);
    let tcp_listener = tokio::net::TcpListener::bind(&config.bind_addr)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to bind {}: {e}", config.bind_addr))?;
    info!(addr = %config.bind_addr, "buzz-relay TCP listening");
    step.finish();

    #[cfg(unix)]
    if let Some(ref uds_path) = config.uds_path {
        use std::os::unix::fs::FileTypeExt as _;
        match std::fs::symlink_metadata(uds_path) {
            Ok(meta) if meta.file_type().is_socket() => {
                let _ = std::fs::remove_file(uds_path);
            }
            Ok(_) => {
                return Err(anyhow::anyhow!(
                    "BUZZ_UDS_PATH {uds_path} exists but is not a socket"
                ));
            }
            Err(_) => {}
        }
        let uds_listener = tokio::net::UnixListener::bind(uds_path)
            .map_err(|e| anyhow::anyhow!("Failed to bind UDS {uds_path}: {e}"))?;
        info!(path = %uds_path, "buzz-relay UDS listening");

        let router_uds = router.clone();
        let mut uds_rx = shutdown_tx.subscribe();
        let uds_handle = tokio::spawn(async move {
            axum::serve(uds_listener, router_uds.into_make_service())
                .with_graceful_shutdown(async move {
                    uds_rx.changed().await.ok();
                })
                .await
                .ok();
        });

        let mut tcp_rx = shutdown_tx.subscribe();
        axum::serve(
            tcp_listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            tcp_rx.changed().await.ok();
        })
        .await
        .map_err(|e| anyhow::anyhow!("TCP server error: {e}"))?;

        let hard_shutdown = shutdown_handle
            .await
            .map_err(|e| anyhow::anyhow!("Shutdown task failed: {e}"))?;
        uds_handle.abort();
        // Cancel and join the JWKS refresh task so it doesn't outlive the process.
        // The hard-exit backstop stays armed until the join completes.
        jwks_refresh_cancel.cancel();
        if let Some(h) = jwks_refresh_handle {
            if let Err(e) = h.await {
                tracing::warn!(error = %e, "NIP-FI: JWKS refresh supervisor join error on shutdown");
            }
        }
        hard_shutdown.abort();
        return Ok(());
    }

    #[cfg(not(unix))]
    if config.uds_path.is_some() {
        tracing::warn!("BUZZ_UDS_PATH set but UDS not supported on this platform");
    }

    // TCP-only path.
    let mut tcp_rx = shutdown_tx.subscribe();
    axum::serve(
        tcp_listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        tcp_rx.changed().await.ok();
    })
    .await
    .map_err(|e| anyhow::anyhow!("Server error: {e}"))?;

    let hard_shutdown = shutdown_handle
        .await
        .map_err(|e| anyhow::anyhow!("Shutdown task failed: {e}"))?;
    // Cancel and join the JWKS refresh task so it doesn't outlive the process.
    // The hard-exit backstop stays armed until the join completes.
    jwks_refresh_cancel.cancel();
    if let Some(h) = jwks_refresh_handle {
        if let Err(e) = h.await {
            tracing::warn!(error = %e, "NIP-FI: JWKS refresh supervisor join error on shutdown");
        }
    }
    hard_shutdown.abort();
    Ok(())
}

/// Wait for SIGTERM (Unix) or Ctrl+C.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = sigterm.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.ok();
    }
}

/// How long shutdown waits for the outbox workers to stop.
const OUTBOX_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Join `workers` by `deadline`. A worker that has not stopped by then is
/// aborted rather than detached, so it cannot keep claiming work.
async fn join_workers(
    workers: Vec<(&'static str, tokio::task::JoinHandle<()>)>,
    deadline: tokio::time::Instant,
) {
    for (name, mut handle) in workers {
        match tokio::time::timeout_at(deadline, &mut handle).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, worker = name, "worker failed during shutdown")
            }
            Err(_) => {
                handle.abort();
                tracing::warn!(
                    worker = name,
                    "worker still running at the shutdown deadline, aborted"
                );
            }
        }
    }
}

/// A process setting's value: its `process_env` parser never fails.
fn process_setting<T: Clone>(
    env: &buzz_relay::settings::registry::EnvSnapshot,
    setting: &buzz_relay::settings::registry::Startup<T>,
) -> T {
    env.get(setting)
        .unwrap_or_else(|error| unreachable!("process settings always parse: {error}"))
}

/// Refresh the exporter recency for legacy event-driven gauges without changing
/// their values.
///
/// `metrics-util` 0.20.4 increments the Prometheus recorder's generation on
/// every gauge operation, including `increment(0.0)`. The recency policy uses
/// that generation, so this retains a steady gauge without a snapshot `set()`
/// racing the lifecycle-relative increments and decrements.
fn refresh_legacy_active_gauge_recency() {
    metrics::gauge!("buzz_ws_connections_active").increment(0.0);
    metrics::gauge!("buzz_ws_authenticated_connections_active").increment(0.0);
    metrics::gauge!("buzz_subscriptions_active").increment(0.0);
}

/// Emit pod-local fleet totals from live in-memory state.
fn emit_in_memory_usage_metrics(state: &AppState) {
    let total_connections = state
        .conn_manager
        .per_community_ws_connections()
        .values()
        .sum::<u64>();
    let users_online = state
        .conn_manager
        .per_community_users_online()
        .values()
        .sum::<u64>();
    let total_subscriptions = state
        .sub_registry
        .per_community_subscriptions()
        .values()
        .sum::<u64>();

    metrics::gauge!("buzz_total_ws_connections").set(total_connections as f64);
    metrics::gauge!("buzz_total_users_online_pod").set(users_online as f64);
    metrics::gauge!("buzz_total_subscriptions").set(total_subscriptions as f64);
    refresh_legacy_active_gauge_recency();
}

/// Run one usage-metrics tick. Every pod emits its own in-memory gauges, while
/// one leader reaps expired invites and erased pin command records and
/// publishes the stored storage snapshot.
async fn run_usage_metrics_tick(
    state: &AppState,
    leader: &mut Option<buzz_db::SessionLeader>,
    storage_metrics: storage_sweep::StorageMetricsMode,
) -> anyhow::Result<()> {
    emit_in_memory_usage_metrics(state);

    let mut demoted = false;
    if let Some(leader_guard) = leader.as_mut() {
        if !leader_guard.is_live().await {
            warn!("Usage metrics leader lock connection failed liveness check; demoting");
            *leader = None;
            demoted = true;
        }
    }
    if leader.is_none() && !demoted {
        *leader = state
            .db
            .try_lock_session_leader(USAGE_METRICS_LOCK_KEY)
            .await?;
        if leader.is_some() {
            info!("Acquired usage metrics leader lock");
        }
    }
    if leader.is_some() {
        let invite_retention_cutoff = chrono::Utc::now() - chrono::Duration::days(30);
        match state
            .db
            .reap_expired_relay_invites(Scope::Fleet, invite_retention_cutoff)
            .await
        {
            Ok(deleted) if deleted > 0 => {
                info!(deleted, "reaped expired relay invites");
            }
            Ok(_) => {}
            Err(error) => {
                warn!(error = %error, "failed to reap expired relay invites");
            }
        }
        match state
            .db
            .reap_expired_pin_command_records(Scope::Fleet)
            .await
        {
            Ok(removed) if removed > 0 => {
                info!(removed, "reaped expired pin command records");
            }
            Ok(_) => {}
            Err(error) => {
                warn!(error = %error, "failed to reap expired pin command records");
            }
        }
        run_storage_sweep_tick(state, storage_metrics).await;
    }

    Ok(())
}

/// Read worker storage snapshots only on the existing leader metrics tick.
async fn run_storage_sweep_tick(state: &AppState, mode: storage_sweep::StorageMetricsMode) {
    if let Err(error) =
        storage_sweep::run_storage_metrics_tick(&state.db, &state.storage_sweep, mode).await
    {
        warn!(error = %error, "failed to load stored storage snapshot; retrying next usage tick");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::{
        counted_partition_audit, join_workers, jwks_next_retry_after_failed_refresh,
        nip_fi_jwks_refresh_loop, refresh_legacy_active_gauge_recency, relay_keypair_from_config,
        run_jwks_refresh_supervisor, run_periodic_until_cancelled, startup_partition_audit,
        PartitionAuditSchedule,
    };

    struct Uninitialized;

    impl buzz_relay::settings::flags::FlagEvaluator for Uninitialized {
        fn bool_value(
            &self,
            _: &str,
            _: &buzz_relay::settings::flags::EvaluationContext,
            _: bool,
        ) -> Option<bool> {
            None
        }
        fn int_value(
            &self,
            _: &str,
            _: &buzz_relay::settings::flags::EvaluationContext,
            _: i64,
        ) -> Option<i64> {
            None
        }
        fn str_value(
            &self,
            _: &str,
            _: &buzz_relay::settings::flags::EvaluationContext,
            _: &str,
        ) -> Option<String> {
            None
        }
        fn initialized(&self) -> bool {
            false
        }
    }

    #[test]
    fn indexer_flags_getter_waits_for_the_provider() {
        let flags = |evaluator: Arc<dyn buzz_relay::settings::flags::FlagEvaluator>| {
            Arc::new(
                buzz_relay::settings::provider::FeatureFlags::from_evaluator("test", evaluator),
            )
        };
        assert!(super::search_indexer_flags_getter(&flags(Arc::new(Uninitialized)))().is_none());
        let served = super::search_indexer_flags_getter(&flags(Arc::new(
            buzz_relay::settings::flags::StaticEvaluator,
        )))()
        .expect("the static provider is always initialized");
        assert!(served.indexing);
        assert!(served.backfill);
        assert_eq!(served.workers, 0);
    }
    use metrics::GaugeFn;
    use metrics_util::{
        debugging::DebugValue,
        registry::{GenerationalAtomicStorage, Registry},
    };

    /// Workers that watch one shared token stop when it is cancelled and are
    /// joined within the deadline. A worker that ignores it is aborted at the
    /// deadline rather than detached, and joining the others is not held up
    /// past that one deadline.
    #[tokio::test(start_paused = true)]
    async fn join_workers_stops_the_stragglers_at_one_shared_deadline() {
        let shutdown = CancellationToken::new();
        let mut workers: Vec<(&'static str, tokio::task::JoinHandle<()>)> = Vec::new();
        for name in ["first", "second"] {
            let stop = shutdown.clone();
            workers.push((name, tokio::spawn(async move { stop.cancelled().await })));
        }
        // Holds a sender that is dropped only when the task is dropped.
        let (alive, gone) = tokio::sync::oneshot::channel::<()>();
        workers.push((
            "stuck",
            tokio::spawn(async move {
                let _alive = alive;
                std::future::pending::<()>().await;
            }),
        ));

        shutdown.cancel();
        let start = tokio::time::Instant::now();
        join_workers(workers, start + Duration::from_secs(10)).await;

        assert_eq!(
            start.elapsed(),
            Duration::from_secs(10),
            "the stuck worker is waited for until the deadline, once"
        );
        assert!(
            gone.await.is_err(),
            "a worker still running at the deadline is aborted, not detached"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_loop_exits_immediately_on_cancellation() {
        let cancel = CancellationToken::new();
        let tick_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_for_tick = Arc::clone(&tick_count);
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            run_periodic_until_cancelled(Duration::from_secs(300), task_cancel, move || {
                let count = Arc::clone(&count_for_tick);
                async move {
                    count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            })
            .await;
        });

        tokio::task::yield_now().await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(1), task)
            .await
            .expect("loop must not wait for the next interval")
            .expect("loop task");
        assert!(tick_count.load(std::sync::atomic::Ordering::Relaxed) <= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn partition_audit_first_tick_matches_startup_cache_state() {
        let period = Duration::from_secs(900);

        let immediate_start = tokio::time::Instant::now();
        let mut schedule = PartitionAuditSchedule::new(period, None);
        schedule.wait().await;
        assert_eq!(tokio::time::Instant::now(), immediate_start);

        // Failure of the first periodic attempt must not delay recovery by 15 minutes.
        schedule.record_attempt(None);
        schedule.wait().await;
        assert_eq!(
            tokio::time::Instant::now() - immediate_start,
            Duration::from_secs(5)
        );

        let delayed_start = tokio::time::Instant::now();
        let schedule = PartitionAuditSchedule::new(period, Some(false));
        schedule.wait().await;
        assert_eq!(tokio::time::Instant::now() - delayed_start, period);

        // A startup pass that left an empty catch-all awaiting advance retries soon.
        let pending_start = tokio::time::Instant::now();
        let schedule = PartitionAuditSchedule::new(period, Some(true));
        schedule.wait().await;
        assert_eq!(
            tokio::time::Instant::now() - pending_start,
            Duration::from_secs(5)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn partition_audit_recovery_backoff_is_bounded_and_completion_ends_retries() {
        let period = Duration::from_secs(900);
        let mut schedule = PartitionAuditSchedule::new(period, None);
        schedule.wait().await;
        for seconds in [5, 10, 20, 40, 60, 60, 60] {
            schedule.record_attempt(None);
            let start = tokio::time::Instant::now();
            schedule.wait().await;
            assert_eq!(
                tokio::time::Instant::now() - start,
                Duration::from_secs(seconds)
            );
        }

        // Completion, not a serving-safe verdict, ends recovery. Later failures
        // retain the cached audit and use the normal cadence.
        for attempt in [Some(false), None, None] {
            schedule.record_attempt(attempt);
            let start = tokio::time::Instant::now();
            schedule.wait().await;
            assert_eq!(tokio::time::Instant::now() - start, period);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn partition_audit_retries_wait_after_slow_attempts() {
        let mut schedule = PartitionAuditSchedule::new(Duration::from_secs(900), None);
        schedule.wait().await;
        tokio::time::advance(Duration::from_secs(120)).await;
        schedule.record_attempt(None);
        let finished = tokio::time::Instant::now();
        schedule.wait().await;
        assert_eq!(
            tokio::time::Instant::now() - finished,
            Duration::from_secs(5)
        );
    }

    /// Waits one scheduled delay and returns how long it was.
    async fn partition_audit_delay(schedule: &PartitionAuditSchedule) -> Duration {
        let start = tokio::time::Instant::now();
        schedule.wait().await;
        tokio::time::Instant::now() - start
    }

    #[tokio::test(start_paused = true)]
    async fn partition_advance_retries_are_bounded_and_reset_once_advanced() {
        let period = Duration::from_secs(900);
        let mut schedule = PartitionAuditSchedule::new(period, Some(true));
        let mut delays = vec![partition_audit_delay(&schedule).await.as_secs()];
        // Failed attempts keep the pending state and spend the same budget.
        for attempt in [
            None,
            Some(true),
            None,
            Some(true),
            Some(true),
            Some(true),
            Some(true),
        ] {
            schedule.record_attempt(attempt);
            delays.push(partition_audit_delay(&schedule).await.as_secs());
        }
        assert_eq!(delays, [5, 10, 20, 40, 60, 60, 60, 60]);
        assert_eq!(
            usize::try_from(super::PARTITION_ADVANCE_RETRY_LIMIT).ok(),
            Some(delays.len())
        );

        // The budget is spent: a catch-all that never advances falls back to
        // the normal period instead of retrying forever.
        for attempt in [Some(true), None, Some(true)] {
            schedule.record_attempt(attempt);
            assert_eq!(partition_audit_delay(&schedule).await, period);
        }

        // Advancing resets the budget and backoff for a later pending catch-all.
        schedule.record_attempt(Some(false));
        assert_eq!(partition_audit_delay(&schedule).await, period);
        schedule.record_attempt(Some(true));
        assert_eq!(
            partition_audit_delay(&schedule).await,
            Duration::from_secs(5)
        );
    }

    fn partition_audit_ok() -> buzz_db::Result<buzz_db::partition::PartitionAudit> {
        Ok(buzz_db::partition::PartitionAudit {
            audited_at: chrono::Utc::now(),
            tables: Vec::new(),
        })
    }

    fn partition_audit_err(detail: &str) -> buzz_db::Result<buzz_db::partition::PartitionAudit> {
        Err(buzz_db::DbError::InvalidData(detail.to_string()))
    }

    /// One recorded counter: name, labels, and value.
    type CounterSample = (String, Vec<(String, String)>, u64);

    /// Drive `future` under a local recorder and return its counter values.
    fn with_partition_counters<F: std::future::Future>(
        future: F,
    ) -> (F::Output, Vec<CounterSample>) {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let output = metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime")
                .block_on(future)
        });
        let counters = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(key, _, _, value)| match value {
                DebugValue::Counter(value) => Some((
                    key.key().name().to_string(),
                    key.key()
                        .labels()
                        .map(|label| (label.key().to_string(), label.value().to_string()))
                        .collect(),
                    value,
                )),
                _ => None,
            })
            .collect();
        (output, counters)
    }

    fn aggregate_audit_failures(counters: &[CounterSample]) -> u64 {
        counters
            .iter()
            .filter(|(name, _, _)| name == "buzz_partition_audit_failures_total")
            .map(|(_, _, value)| value)
            .sum()
    }

    #[test]
    fn startup_partition_audit_counts_only_a_failed_fallback_once() {
        let (audit, counters) = with_partition_counters(startup_partition_audit(
            async { partition_audit_err("partition creation failed") },
            || async { partition_audit_err("catalog audit failed") },
        ));
        assert!(audit.is_none());
        assert_eq!(aggregate_audit_failures(&counters), 1);

        // A DDL failure recovered by the fallback audit is not an audit failure.
        let (audit, counters) = with_partition_counters(startup_partition_audit(
            async { partition_audit_err("partition creation failed") },
            || async { partition_audit_ok() },
        ));
        assert!(audit.is_some());
        assert_eq!(aggregate_audit_failures(&counters), 0);

        let (audit, counters) = with_partition_counters(startup_partition_audit(
            async { partition_audit_ok() },
            || async { panic!("successful ensure must not run the fallback audit") },
        ));
        assert!(audit.is_some());
        assert_eq!(aggregate_audit_failures(&counters), 0);
    }

    #[test]
    fn periodic_partition_audit_counts_each_failed_attempt() {
        let (result, counters) =
            with_partition_counters(counted_partition_audit(async { partition_audit_ok() }));
        assert!(result.is_ok());
        assert_eq!(aggregate_audit_failures(&counters), 0);

        let ((), counters) = with_partition_counters(async {
            for _ in 0..2 {
                assert!(
                    counted_partition_audit(async { partition_audit_err("timeout") })
                        .await
                        .is_err()
                );
            }
        });
        assert_eq!(aggregate_audit_failures(&counters), 2);
    }

    #[test]
    fn unreachable_database_startup_counts_one_aggregate_audit_failure() {
        let (audit, counters) = with_partition_counters(async {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(Duration::from_millis(200))
                .connect_lazy("postgres://127.0.0.1:1/buzz")
                .expect("lazy test pool");
            let db = buzz_db::Db::from_pool(pool);
            let months_ahead = buzz_db::partition::PARTITION_MANAGER_MONTHS_AHEAD;
            let policy = buzz_db::partition::PartitionMaintenancePolicy {
                create_enabled: true,
                advance_enabled: false,
            };
            startup_partition_audit(db.maintain_partitions(months_ahead, policy), || {
                db.audit_partitions(months_ahead)
            })
            .await
        });
        assert!(audit.is_none());
        assert_eq!(aggregate_audit_failures(&counters), 1);
        // Each per-table attempt, including the one inside maintenance, still has
        // its own error outcome.
        let errors: u64 = counters
            .iter()
            .filter(|(name, labels, _)| {
                name == "buzz_partition_audit_runs_total"
                    && labels.contains(&("table".to_string(), "events".to_string()))
                    && labels.contains(&("outcome".to_string(), "error".to_string()))
            })
            .map(|(_, _, value)| value)
            .sum();
        assert_eq!(errors, 2, "events");
    }

    #[test]
    fn opt_in_flags_default_off() {
        use buzz_relay::process_env::opt_in as opt_in_flag;
        assert!(!opt_in_flag(None));
        assert!(!opt_in_flag(Some("")));
        assert!(!opt_in_flag(Some("false")));
        assert!(!opt_in_flag(Some("0")));
        assert!(!opt_in_flag(Some("no")));

        assert!(opt_in_flag(Some("true")));
        assert!(opt_in_flag(Some("TRUE")));
        assert!(opt_in_flag(Some(" 1 ")));
        assert!(opt_in_flag(Some("yes")));
        assert!(opt_in_flag(Some("on")));
    }

    #[test]
    fn configured_relay_identity_is_preserved() {
        let configured = nostr::Keys::generate();
        let secret = configured.secret_key().to_secret_hex();

        let selected = relay_keypair_from_config(Some(&secret)).expect("configured key");

        assert_eq!(selected.public_key(), configured.public_key());
    }

    #[test]
    fn missing_relay_identity_is_rejected() {
        let result = relay_keypair_from_config(None);

        assert!(result.is_err());
    }

    #[test]
    fn test_legacy_gauge_recency_refresh_preserves_lifecycle_deltas() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            let connections = metrics::gauge!("buzz_ws_connections_active");
            let authenticated = metrics::gauge!("buzz_ws_authenticated_connections_active");
            let subscriptions = metrics::gauge!("buzz_subscriptions_active");
            connections.increment(1.0);
            authenticated.increment(1.0);
            subscriptions.increment(1.0);

            refresh_legacy_active_gauge_recency();

            connections.decrement(1.0);
            authenticated.decrement(1.0);
            subscriptions.increment(1.0);
        });

        let values = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .map(|(key, _, _, value)| {
                let DebugValue::Gauge(value) = value else {
                    panic!("{} must be a gauge", key.key().name());
                };
                (key.key().name().to_owned(), value.into_inner())
            })
            .collect::<std::collections::HashMap<_, _>>();

        assert_eq!(values.get("buzz_ws_connections_active"), Some(&0.0));
        assert_eq!(
            values.get("buzz_ws_authenticated_connections_active"),
            Some(&0.0)
        );
        assert_eq!(values.get("buzz_subscriptions_active"), Some(&2.0));
    }

    #[test]
    fn test_legacy_gauge_recency_refresh_advances_generation() {
        let registry = Registry::new(GenerationalAtomicStorage::atomic());
        let key = metrics::Key::from_name("legacy");
        let gauge = registry.get_or_create_gauge(&key, Clone::clone);
        gauge.increment(1.0);
        let generation_before = gauge.get_generation();
        gauge.increment(0.0);

        assert!(gauge.get_generation() > generation_before);
    }

    #[test]
    fn test_idle_timeout_is_at_least_three_metric_refresh_intervals() {
        use buzz_relay::process_env::usage_metrics_idle_timeout_secs as idle;
        assert_eq!(idle(None, 300), 900);
        assert_eq!(idle(Some("10"), 1_000), 3_000);
        assert_eq!(idle(None, 86_400), 259_200);
    }

    // ── F1: JWKS hard-dead recovery cadence ──────────────────────────────────
    //
    // Once a snapshot is gone the relay fails closed (503 on every FI ingress),
    // so recovery must use the fast cold cadence, never the slow warm interval.
    //
    // Mutation oracle: schedule a failed refresh one full interval out (the old
    // `*last = now` behaviour) → `hard_dead_warm_issuer_resets_to_fast_cadence`
    // sees the retry at T=120 instead of T=65, and `f1_…` sees a 300 s gap.

    /// A warm issuer whose refresh finds no live snapshot (hard deadline
    /// passed) must retry at the 5 s fast cadence, not after another interval.
    #[tokio::test(start_paused = true)]
    async fn hard_dead_warm_issuer_resets_to_fast_cadence() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fetch_count = Arc::new(AtomicUsize::new(0));
        let count_for_fetch = Arc::clone(&fetch_count);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let task = tokio::spawn(nip_fi_jwks_refresh_loop(
            vec![("issuer-dead".to_string(), 60, true)],
            move |_| {
                let c = Arc::clone(&count_for_fetch);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    false
                }
            },
            cancel_task,
        ));
        tokio::task::yield_now().await;

        // Warm issuer: first refresh one interval out (T=60); it finds nothing.
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            1,
            "warm issuer refreshes at T=60"
        );

        // Hard-dead → 5 s fast retry at T=65, not T=120.
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            2,
            "F1: a warm issuer with no live snapshot must retry after 5 s (T=65); \
             scheduling the retry a full interval out leaves it waiting until T=120"
        );

        cancel.cancel();
        task.await.expect("refresh loop task");
    }

    #[test]
    fn cold_issuer_doubles_backoff() {
        // Already cold (warmed=false), snapshot still unavailable: backoff doubles.
        let (new_warmed, new_backoff, retry_secs) =
            jwks_next_retry_after_failed_refresh(false, 10u64);
        assert!(!new_warmed);
        assert_eq!(new_backoff, 20, "cold backoff doubles");
        assert_eq!(retry_secs, 20);
    }

    #[test]
    fn cold_issuer_backoff_capped_at_300() {
        let (_, new_backoff, retry_secs) = jwks_next_retry_after_failed_refresh(false, 200u64);
        assert_eq!(new_backoff, 300, "cold backoff capped at 300 s");
        assert_eq!(retry_secs, 300);
    }

    // ── F1 production-seam test ───────────────────────────────────────────────
    //
    // Drives `run_jwks_refresh_supervisor` — the exact function the production
    // spawn calls — over a real `ProductionJwksSource<ToggleJwksFetcher>` with
    // the production fetch shape (`get_snapshot(..).is_some()`), through:
    // worker panic → supervisor restart → hard-dead tick → 5 s fast retry →
    // recovery. It then proves admission is restored via
    // `IssuerKeySource::key_set`, the exact lock-free read
    // `FederatedAssertionVerifier` performs per token (`None` → 503).
    //
    // Paused Tokio time auto-advances to the next timer whenever the test
    // blocks, and `ToggleJwksFetcher::fetch_done` fires after every real fetch,
    // so each `notified()` resolves exactly when the loop's own due-selection
    // ran a fetch.
    //
    // Mutation oracle:
    // 1. Replace the supervisor's restart loop with a single bare spawn: the
    //    injected panic kills refresh for good → no fetch ever runs → the
    //    first `notified()` times out.
    // 2. Schedule a failed refresh a full interval out: the gap between
    //    attempts is 300 s → `elapsed_secs <= 10` fails.
    // 3. Stub the fetch to always fail: the cache never warms → `key_set`
    //    stays `None`.
    // 4. Restart from the startup tuples (drop the cold re-seed): the first
    //    post-restart fetch waits the warm 300 s interval → `restart_gap_secs`
    //    assertion fails.
    #[tokio::test(start_paused = true)]
    async fn f1_supervisor_loop_drives_recovery_and_restores_admission() {
        use buzz_auth::{
            IssuerJwksConfig, IssuerKeySource, JwksSourceContract, ProductionJwksSource,
            ToggleJwksFetcher,
        };
        use std::sync::atomic::{AtomicBool, Ordering};

        const ISSUER: &str = "https://idp.loop-test.example";
        const INTERVAL: u64 = 300;

        let fetcher = ToggleJwksFetcher::new(false);
        let toggle = Arc::clone(&fetcher.available);
        let fetch_done = Arc::clone(&fetcher.fetch_done);
        let config = IssuerJwksConfig {
            issuer: ISSUER.to_string(),
            contract: JwksSourceContract::new(
                format!("https://{ISSUER}/.well-known/jwks.json"),
                INTERVAL,
                3600,
            )
            .expect("valid test contract"),
        };
        let source =
            Arc::new(ProductionJwksSource::new(vec![config], fetcher).expect("non-empty config"));
        assert!(
            IssuerKeySource::key_set(source.as_ref(), ISSUER).is_none(),
            "F1: key_set must be None before recovery (fetcher unavailable)"
        );

        // The issuer was warm at startup, so the first refresh is due at +300 s.
        // That first refresh panics (a worker bug), which only the supervisor
        // survives.
        let panicked = Arc::new(AtomicBool::new(false));
        let panicked_at = Arc::new(std::sync::Mutex::new(None::<tokio::time::Instant>));
        let panicked_at_fetch = Arc::clone(&panicked_at);
        let cancel = CancellationToken::new();
        let fetch_source = Arc::clone(&source);
        let supervisor_task = tokio::spawn(run_jwks_refresh_supervisor(
            vec![(ISSUER.to_string(), INTERVAL, true)],
            move |issuer: &str| {
                let src = Arc::clone(&fetch_source);
                let iss = issuer.to_owned();
                let panicked = Arc::clone(&panicked);
                let panicked_at = Arc::clone(&panicked_at_fetch);
                async move {
                    if !panicked.swap(true, Ordering::SeqCst) {
                        *panicked_at.lock().unwrap() = Some(tokio::time::Instant::now());
                        panic!("F1: injected refresh-worker panic");
                    }
                    src.get_snapshot(&iss).await.is_some()
                }
            },
            cancel.clone(),
        ));

        // Attempt 1 (after the restart): hard-dead tick, fetcher unavailable.
        tokio::time::timeout(Duration::from_secs(1000), fetch_done.notified())
            .await
            .expect(
                "F1: a fetch must run after the injected panic; a bare spawn \
                 without the supervisor's restart never refreshes again",
            );
        let clock_after_attempt1 = tokio::time::Instant::now();
        // The issuer was warm at startup but has no snapshot when the worker
        // panics, so the restart must use the cold cadence: restart backoff
        // (1 s) + 5 s, not the startup-warm 300 s interval.
        let restart_gap_secs =
            (clock_after_attempt1 - panicked_at.lock().unwrap().expect("panic recorded")).as_secs();
        assert!(
            restart_gap_secs <= 1 + 5,
            "F1: first post-restart fetch must follow the cold cadence; gap={restart_gap_secs}s"
        );
        assert!(
            IssuerKeySource::key_set(source.as_ref(), ISSUER).is_none(),
            "F1: key_set must still be None after the failed tick"
        );

        // Attempt 2: fast retry with the fetcher back up.
        toggle.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(1000), fetch_done.notified())
            .await
            .expect("F1: attempt 2 must fire within 1000 virtual seconds");
        let elapsed_secs = (tokio::time::Instant::now() - clock_after_attempt1).as_secs();
        assert!(
            elapsed_secs <= 10,
            "F1: attempt 2 must follow attempt 1 at the 5 s fast cadence; elapsed={elapsed_secs}s"
        );

        assert!(
            IssuerKeySource::key_set(source.as_ref(), ISSUER).is_some(),
            "F1: after supervisor-driven recovery key_set must return Some (admission restored)"
        );

        cancel.cancel();
        supervisor_task
            .await
            .expect("supervisor exits cleanly on cancel");
    }

    // ── F4: JWKS refresh-interval anchoring ───────────────────────────────────
    //
    // The fix: `*last = tokio::time::Instant::now()` is called AFTER the fetch
    // awaits, not before (where `now` was captured pre-fetch).  Under nonzero
    // fetch latency, scheduling from pre-fetch would drift the interval backward
    // on every cycle.
    //
    // Test matrix:
    //   A. Nonzero fetch latency: a 10s fetch inside a 60s interval → the next
    //      refresh is scheduled 60s after the fetch completes (70s from start),
    //      not 60s after the pre-fetch `now` (which would be ≈60s from start).
    //   B. Fetch failure still advances `last`, preventing a tight-loop.
    //      The loop continues; the third cycle fires at the correct deadline.
    //   C. Hard deadline with early-cache: when interval=60 and hard_deadline=90s,
    //      the loop fires at T=60; at T=70 (post-fetch) last=70, next due at
    //      T=130. The `hard_deadline` is enforced by `ProductionJwksSource`, NOT
    //      by the timer loop — the loop only tracks refresh cadence.
    //   D. The production adapter's `.is_some()` contract: "a live snapshot
    //      exists" (not "the last fetch succeeded"). After a failed refresh the
    //      previously-cached snapshot may still be live; `src.get_snapshot().is_some()`
    //      returns true in that case.  The timer loop treats the boolean as an
    //      opaque "notify" / "warn" signal, not as a freshness oracle.
    //
    // Falsifying mutation: change `*last = tokio::time::Instant::now()` to
    // `*last = now` (where `now` is the pre-await snapshot).  Test A fails
    // because the second refresh fires at T≈60s rather than T≈70s.

    /// Nonzero fetch latency: second refresh must be anchored to post-fetch instant.
    #[tokio::test(start_paused = true)]
    async fn jwks_refresh_interval_anchored_to_post_fetch_instant() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fetch_count = Arc::new(AtomicUsize::new(0));
        let second_fetch_instant: Arc<std::sync::Mutex<Option<tokio::time::Instant>>> =
            Arc::new(std::sync::Mutex::new(None));

        let count_clone = Arc::clone(&fetch_count);
        let instant_clone = Arc::clone(&second_fetch_instant);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();

        // 10s simulated fetch latency, 60s interval.
        let fetch_latency = Duration::from_secs(10);
        let interval_secs = 60u64;

        let task = tokio::spawn(async move {
            nip_fi_jwks_refresh_loop(
                vec![("issuer-a".to_string(), interval_secs, true)],
                move |_issuer| {
                    let n = count_clone.fetch_add(1, Ordering::SeqCst);
                    let instant_ref = Arc::clone(&instant_clone);
                    let latency = fetch_latency;
                    Box::pin(async move {
                        // Simulate nonzero fetch latency.
                        tokio::time::sleep(latency).await;
                        if n == 1 {
                            // Record when the second fetch completes.
                            *instant_ref.lock().unwrap() = Some(tokio::time::Instant::now());
                        }
                        true // success
                    })
                },
                cancel_task,
            )
            .await;
        });

        // Time T=0: loop starts with last=now.
        tokio::task::yield_now().await;

        // Advance to T=60s: first refresh becomes due.
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;

        // Advance through the 10s fetch latency to T=70s.
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;

        // At T=70 the first fetch completes; last is now ~70s.
        // A second refresh is due 60s later, at T=130.  Verify it does NOT fire at T=120.
        tokio::time::advance(Duration::from_secs(59)).await; // T=129
        tokio::task::yield_now().await;
        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            1,
            "second refresh must NOT fire before post-fetch last + interval_secs; \
             at T=129 only one fetch should have completed. \
             Falsifying mutation: use pre-fetch `now` for `last` update → second fetch fires at T≈120"
        );

        // Advance to T=131: second refresh is now overdue (post-fetch last + 60 ≤ 131).
        tokio::time::advance(Duration::from_secs(2)).await; // T=131
        tokio::task::yield_now().await;
        // Sleep through the 10s fetch latency.
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;

        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            2,
            "second refresh must have fired by T=141 (post-fetch last ~70 + 60 + 10 fetch latency)"
        );

        cancel.cancel();
        task.await.expect("refresh loop task");
    }

    /// Success waits a full interval; failure (no live snapshot) retries at
    /// the fast cadence — 5 s after a warm issuer dies, then doubling.
    #[tokio::test(start_paused = true)]
    async fn jwks_refresh_success_waits_interval_failure_uses_fast_backoff() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fetch_count = Arc::new(AtomicUsize::new(0));
        let count_for_fetch = Arc::clone(&fetch_count);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();

        // Outcomes by attempt: ok, fail, fail, ok, …
        let task = tokio::spawn(async move {
            nip_fi_jwks_refresh_loop(
                vec![("issuer-b".to_string(), 60, true)],
                move |_| {
                    let c = Arc::clone(&count_for_fetch);
                    Box::pin(async move {
                        let n = c.fetch_add(1, Ordering::SeqCst);
                        !matches!(n, 1 | 2)
                    })
                },
                cancel_task,
            )
            .await;
        });
        tokio::task::yield_now().await;

        let mut t = 0u64;
        let mut expect_at = |target: u64, count: usize, why: &'static str| {
            let step = target - t;
            t = target;
            let fetch_count = Arc::clone(&fetch_count);
            async move {
                tokio::time::advance(Duration::from_secs(step)).await;
                tokio::task::yield_now().await;
                assert_eq!(
                    fetch_count.load(Ordering::SeqCst),
                    count,
                    "T={target}: {why}"
                );
            }
        };
        expect_at(60, 1, "warm issuer's first refresh (ok) after one interval").await;
        expect_at(119, 1, "success waits a full interval").await;
        expect_at(120, 2, "second refresh (fails) one interval after success").await;
        expect_at(124, 2, "no retry before the 5 s fast cadence").await;
        expect_at(125, 3, "warm→dead retries after 5 s, not a full interval").await;
        expect_at(134, 3, "cold backoff doubles to 10 s").await;
        expect_at(135, 4, "cold retry (ok) at +10 s").await;
        expect_at(194, 4, "recovered issuer waits a full interval again").await;
        expect_at(195, 5, "next refresh one interval after recovery").await;

        cancel.cancel();
        task.await.expect("refresh loop task");
    }

    /// Shutdown is bounded: cancel drops an in-flight fetch and no further
    /// due issuer is fetched, so the supervisor join cannot outlast the drain
    /// backstop behind unreachable IdPs.
    #[tokio::test(start_paused = true)]
    async fn jwks_refresh_cancel_drops_in_flight_fetch_and_skips_remaining_issuers() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let first_started = Arc::new(AtomicBool::new(false));
        let second_fetches = Arc::new(AtomicUsize::new(0));
        let (started, second) = (Arc::clone(&first_started), Arc::clone(&second_fetches));
        let cancel = CancellationToken::new();

        // Both issuers are cold, so both come due together at T=5.
        let supervisor = tokio::spawn(run_jwks_refresh_supervisor(
            vec![
                ("issuer-a".to_string(), 60, false),
                ("issuer-b".to_string(), 60, false),
            ],
            move |issuer: &str| {
                let is_first = issuer == "issuer-a";
                let (started, second) = (Arc::clone(&started), Arc::clone(&second));
                Box::pin(async move {
                    if is_first {
                        started.store(true, Ordering::SeqCst);
                        std::future::pending::<bool>().await
                    } else {
                        second.fetch_add(1, Ordering::SeqCst);
                        true
                    }
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
            },
            cancel.clone(),
        ));

        // Let the supervisor spawn the worker and seed its schedule at T=0.
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(5)).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            first_started.load(Ordering::SeqCst),
            "first issuer fetch is in flight"
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), supervisor)
            .await
            .expect("supervisor must finish promptly after cancel")
            .expect("supervisor task");
        assert_eq!(
            second_fetches.load(Ordering::SeqCst),
            0,
            "no issuer may be fetched after cancel"
        );
    }

    // ── Test C: hard-deadline is enforced by ProductionJwksSource, not the timer ──
    //
    // The timer loop is cadence-only: it fires at `last + interval_secs`.
    // The `hard_deadline` in `ProductionJwksSource` is a separate contract that
    // the timer loop does not enforce directly.  This test proves the timer loop
    // fires at T=60 (interval) and then again at approximately T=130
    // (post-fetch last ~70 + interval 60), with no spurious fires in between.
    //
    // A "cache-returns-early" fetch is simulated by the fetch returning `true`
    // (a live snapshot is available).  This is the `.is_some()` contract: the
    // production adapter returns `true` when a snapshot exists, which may be a
    // cached snapshot even after a transient failure — NOT "fetch succeeded".
    //
    // Falsifying mutation (timer): advancing the interval check to use
    // `last + hard_deadline_secs` instead of `last + interval_secs` would
    // cause the first fire to happen at T=90 instead of T=60; the T=60 assert
    // would fire.  This confirms the timer does not conflate hard_deadline with
    // interval.
    #[tokio::test(start_paused = true)]
    async fn jwks_refresh_interval_is_cadence_only_not_hard_deadline() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fetch_count = Arc::new(AtomicUsize::new(0));
        let count_clone = Arc::clone(&fetch_count);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();

        // interval=60s, simulating a hard_deadline of 90s at the source level.
        // The timer loop receives only (issuer, interval=60) — it knows nothing
        // about hard_deadline.  The hard_deadline enforcement belongs to
        // ProductionJwksSource, not here.
        let task = tokio::spawn(async move {
            nip_fi_jwks_refresh_loop(
                vec![("issuer-c".to_string(), 60, true)],
                move |_| {
                    let c = Arc::clone(&count_clone);
                    Box::pin(async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        // Returns true = "a live snapshot exists" (cache-hit).
                        // This is the production .is_some() contract.
                        true
                    })
                },
                cancel_task,
            )
            .await;
        });

        tokio::task::yield_now().await;

        // First fire at T=60 (interval).
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            1,
            "first refresh fires at T=60 (interval boundary). \
             Falsifying mutation: if the loop used hard_deadline instead of interval → fires at T=90"
        );

        // No spurious fire at T=89 (before the hard-deadline would matter).
        tokio::time::advance(Duration::from_secs(29)).await; // T=89
        tokio::task::yield_now().await;
        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            1,
            "no spurious fire at T=89; next scheduled fire is at T=60+60=120 (cadence only)"
        );

        // Next fire at T=120 (post-fetch last=60 + interval=60).
        tokio::time::advance(Duration::from_secs(31)).await; // T=120
        tokio::task::yield_now().await;
        assert_eq!(
            fetch_count.load(Ordering::SeqCst),
            2,
            "second refresh fires at T=120; cadence-only scheduling confirmed"
        );

        cancel.cancel();
        task.await.expect("refresh loop task");
    }
}

// ── F5: Composition — production timer + ProductionJwksSource ─────────────────
//
// Tests that `nip_fi_jwks_refresh_loop` and `ProductionJwksSource` compose
// correctly across four scenarios that individual tests cannot cover separately:
//
// 1. **Nonzero fetch latency**: a 10s simulated fetch inside a 60s interval;
//    the second refresh is anchored to post-fetch instant (T≈130, not T≈120).
// 2. **Not-due cache hit**: at T=59 (one second before the interval) the source
//    returns the cached snapshot immediately without fetching; fetch_count stays
//    at 1.  The timer loop's boolean return (`is_some()`) correctly reflects a
//    live snapshot from the cache.
// 3. **Failure does not extend snapshot freshness**: after a failed refresh
//    the source's hard_deadline is unchanged (no new snapshot was committed);
//    the previous snapshot remains valid until its original deadline.
// 4. **Hard-deadline cleared by source**: the source clears an expired snapshot
//    on the next `get_snapshot()` call; the timer loop then fires a second
//    fetch and the source commits the fresh snapshot.
//
// ProductionJwksSource uses a controlled clock (`new_with_clock`) so tests
// advance time without wall-clock sleeps.  The timer loop uses tokio's paused
// clock for its own `sleep_until`.
//
// Falsifying mutations:
//   - Remove clock injection → test times out (wall time, unpaused).
//   - Remove `*last = Instant::now()` post-fetch → second refresh fires at T≈120
//     (before T=130 assertion) — test A fails.
//   - Return `true` from the failure path → false positive on the failure test.
//
// These tests are in `mod composition_tests` to isolate their `use` declarations.
#[cfg(test)]
mod composition_tests {
    use buzz_auth::{
        IssuerJwksConfig, JwksFetchError, JwksSourceContract, ProductionJwksSource,
        ScriptedJwksFetcher,
    };
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    use super::nip_fi_jwks_refresh_loop;
    use super::warm_nip_fi_jwks_snapshots;

    fn test_jwks(kid: &str) -> String {
        format!(
            r#"{{"keys":[{{"kty":"EC","crv":"P-256","x":"f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU","y":"x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0","use":"sig","alg":"ES256","kid":"{kid}"}}]}}"#
        )
    }

    fn make_source_config(issuer: &str, refresh: u64, hard_deadline: u64) -> IssuerJwksConfig {
        IssuerJwksConfig {
            issuer: issuer.to_owned(),
            contract: JwksSourceContract::new(
                format!("https://{issuer}/.well-known/jwks.json"),
                refresh,
                hard_deadline,
            )
            .expect("valid test contract"),
        }
    }

    // ── Composition A: nonzero fetch latency, not-due cache hit ─────────────
    //
    // Scenario:
    //   T=0: source has no snapshot.  Timer fires at T=60, fetch takes 10s.
    //   T=59: cache NOT due (age < refresh=60) — source returns None (not yet
    //         populated) but the timer's boolean treats None as "no snapshot".
    //         Actually we advance to T=70 to pass the first fetch, then test
    //         the not-due case at T=129 (post-fetch last ≈70, next due ≈130).
    //   T=129: cache is NOT due (age = 129-70 = 59 < 60); timer has not re-fired.
    //   T=131: cache is due; second fetch fires and completes at T=141.
    //
    // The not-due case proves `ProductionJwksSource.get_snapshot()` returns the
    // cached snapshot without fetching when `age < refresh_interval`.  After the
    // first fetch at T=70, the timer advances `last` to T=70; the next sleep
    // waits until T=70+60=130.  So at T=129 the timer has not re-fired:
    // `callback_start_count` stays at 1 and `fetch_count` stays at 1.
    // The test proves fetch_count stays at 1 at T=129 and advances to 2 by T=141.
    #[tokio::test(start_paused = true)]
    async fn composition_nonzero_latency_and_not_due_cache_hit() {
        const ISSUER: &str = "comp-a.issuer.test";
        const REFRESH: u64 = 60;
        const HARD_DEADLINE: u64 = 90;
        const FETCH_LATENCY_SECS: u64 = 10;

        // Controlled clock for the source: starts at T0.
        let t0_secs = chrono::Utc::now().timestamp();
        let clock_secs = Arc::new(std::sync::atomic::AtomicI64::new(t0_secs));
        let clock2 = Arc::clone(&clock_secs);
        let clock3 = Arc::clone(&clock_secs); // for the task closure
        let now_fn: Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync> =
            Arc::new(move || {
                chrono::DateTime::from_timestamp(clock2.load(Ordering::SeqCst), 0)
                    .unwrap_or(chrono::DateTime::UNIX_EPOCH)
            });

        // Two responses: first succeeds (populates cache), second succeeds.
        let fetcher = ScriptedJwksFetcher::new([Ok(test_jwks("key-a1")), Ok(test_jwks("key-a2"))]);
        let fetcher_count = Arc::clone(&fetcher.call_count);

        // Track how many times the timer callback is *entered* (not just how many
        // fetches complete).  This distinguishes the pre-fetch-last timing mutation:
        // restoring `last = now` before the fetch would cause the second callback to
        // fire at T≈120 (not T≈130), because pre-fetch `last=T60` yields
        // next_due = T60+60=T120; post-fetch `last=T70` yields next_due = T70+60=T130.
        // At T=129 the second callback has already entered under the mutation →
        // callback_start_count == 2.
        let callback_start_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let callback_start_count_task = Arc::clone(&callback_start_count);

        let source = Arc::new(
            ProductionJwksSource::new_with_clock(
                vec![make_source_config(ISSUER, REFRESH, HARD_DEADLINE)],
                fetcher,
                Arc::clone(&now_fn),
            )
            .expect("valid source"),
        );

        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let source_task = Arc::clone(&source);

        let task = tokio::spawn(async move {
            nip_fi_jwks_refresh_loop(
                vec![(ISSUER.to_owned(), REFRESH, true)],
                move |issuer| {
                    let s = Arc::clone(&source_task);
                    let issuer = issuer.to_owned();
                    let clock_ref = Arc::clone(&clock3);
                    let start_ctr = Arc::clone(&callback_start_count_task);
                    Box::pin(async move {
                        // Record callback entry before any fetch work.
                        start_ctr.fetch_add(1, Ordering::SeqCst);
                        // Simulate nonzero fetch latency by advancing tokio time
                        // and the source clock by FETCH_LATENCY_SECS.
                        // The source clock advances so `fetched_at` is set correctly.
                        tokio::time::sleep(Duration::from_secs(FETCH_LATENCY_SECS)).await;
                        clock_ref.fetch_add(FETCH_LATENCY_SECS as i64, Ordering::SeqCst);
                        s.get_snapshot(&issuer).await.is_some()
                    })
                },
                cancel_task,
            )
            .await;
        });

        // T=0: loop starts.
        tokio::task::yield_now().await;

        // Advance to T=60: first refresh due.
        tokio::time::advance(Duration::from_secs(60)).await;
        clock_secs.store(t0_secs + 60, Ordering::SeqCst);
        tokio::task::yield_now().await;

        // Advance through 10s fetch latency to T=70.
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;

        // At T=70: first fetch completed; post-fetch last ≈70; next due ≈130.
        // cache has a snapshot with fetched_at ≈70.
        assert_eq!(
            fetcher_count.load(Ordering::SeqCst),
            1,
            "composition A: exactly one fetch at T=70"
        );

        // T=129: NOT due (age = 129-70 = 59 < 60). No second fetch.
        tokio::time::advance(Duration::from_secs(59)).await; // T=129
        clock_secs.store(t0_secs + 129, Ordering::SeqCst);
        tokio::task::yield_now().await;

        // T=129: assert both timing and cache-hit claims.
        assert_eq!(
            callback_start_count.load(Ordering::SeqCst),
            1,
            "composition A: timer callback must NOT have been entered a second time at T=129. \
             Falsifying mutation: restore pre-fetch `last = now` in the refresh loop → \
             second callback fires at T≈120 (not T≈130: pre-fetch `last=T60` yields \
             next_due = T60+60=T120; post-fetch `last=T70` yields next_due = T70+60=T130; \
             the mutation makes the callback enter at T≈120, before T=129) → \
             callback_start_count == 2 at T=129."
        );
        assert_eq!(
            fetcher_count.load(Ordering::SeqCst),
            1,
            "composition A: cache not-due at T=129 — no second fetch.              Falsifying mutation: remove the not-due short-circuit from get_snapshot →              second fetcher call at T=129 → count == 2."
        );

        // Verify the source serves the cached snapshot without fetching.
        // get_snapshot advances the source clock by 0 (no latency here).
        let snap = source.get_snapshot(ISSUER).await;
        assert!(
            snap.is_some(),
            "composition A: cached snapshot must be live at T=129 (hard_deadline is T≈160)"
        );
        assert_eq!(
            fetcher_count.load(Ordering::SeqCst),
            1,
            "composition A: get_snapshot at T=129 must NOT trigger a new fetch"
        );

        // T=131: second refresh is due (post-fetch last ≈70 + 60 = 130 ≤ 131).
        tokio::time::advance(Duration::from_secs(2)).await; // T=131
        clock_secs.store(t0_secs + 131, Ordering::SeqCst);
        tokio::task::yield_now().await;

        // Advance through 10s fetch latency.
        tokio::time::advance(Duration::from_secs(10)).await; // T=141
        clock_secs.store(t0_secs + 141, Ordering::SeqCst);
        tokio::task::yield_now().await;

        assert_eq!(
            fetcher_count.load(Ordering::SeqCst),
            2,
            "composition A: second fetch by T=141 (post-fetch last ≈70 + interval 60 + fetch 10)"
        );

        cancel.cancel();
        task.await.expect("refresh loop task");
    }

    // ── Composition B: fetch failure does not extend snapshot freshness ──────
    //
    // A successful first fetch populates the snapshot (hard_deadline = T0+90).
    // Verified claims (Claims 1-2 via direct source; Claim 3 via timer callback;
    // Claim 4 via direct source recovery):
    //
    //   1. After a failed refresh at T=61, the previous snapshot is still served
    //      (it is before its hard_deadline: T0+61 < T0+90).
    //   2. The generation is unchanged (no new snapshot committed on failure).
    //   3. At T=122 (past hard_deadline T0+90), the timer callback returns false
    //      (source returns None — snapshot cleared, continuing failure cannot revive it).
    //      Confirmed via both the timer callback signal and a direct source call.
    //   4. After a successful fetch at T=123, the snapshot is recovered — Some.
    //
    // Clock design: both layers share a single Tokio paused clock.
    //   - `nip_fi_jwks_refresh_loop` uses `tokio::time::sleep_until`.
    //   - `ProductionJwksSource` uses a `now_fn` bridged to the same paused clock
    //     via `t0_instant` / `t0_utc` offsets — advancing Tokio time drives both.
    //
    // Response queue (5 total):
    //   response[0]: ok  — warm at T=0 (direct call)
    //   response[1]: fail — stale at T=61 (direct call, snapshot still live)
    //   response[2]: fail — timer callback due T=121, observes T=122 (source T=122 > deadline T=90
    //                        → snapshot cleared → fetch → None → callback returns false)
    //   response[3]: fail — direct call at T=122 (confirms still None; Claim 3 source)
    //   response[4]: ok  — direct call at T=123 (recovery; Claim 4)
    //
    // Sequence:
    //   T=0:   warm (response[0]). Timer NOT yet spawned (Claims 1-2 use direct calls).
    //   T=61:  direct call → stale fail (response[1]) → live snapshot → Claims 1+2.
    //   T=61:  spawn timer. Timer `last = T=61`. First callback due at T=61+60=T=121.
    //   T=122: advance Tokio past the T=121 due time; callback observes T=122. Source: T=122 > deadline=90
    //          → snapshot cleared → fetch response[2]=fail → None → callback returns
    //          false → warn! emitted. callback_count=1.
    //   Wait for callback_count >= 1, then cancel.
    //   T=122: direct call (response[3]=fail) → None. Claim 3 confirmed.
    //   T=123: direct call (response[4]=ok) → Some. Claim 4 confirmed.
    //
    // Falsifying mutation: "store snapshot on failure with extended deadline"
    // sets deadline to T0+61+90=T0+151. At observed T=122:
    //   - now=T0+122 >= deadline=T0+151 is FALSE → snapshot live, NOT cleared.
    //   - age_secs = T0+122 - T0+61 = 61 >= 60 → stale → fetch response[2]=fail.
    //   - Snapshot NOT cleared → fetch fails → but old snapshot kept (live) → Some.
    //   - Callback returns TRUE (not false) → callback_returned_false stays false
    //   - assertion fires: callback_returned_false must be true.
    //   At T=122 direct call: same logic → Some → Claim 3 (is_none()) assertion fires.
    #[tokio::test(start_paused = true)]
    async fn composition_failure_does_not_extend_snapshot_freshness() {
        const ISSUER: &str = "comp-b.issuer.test";
        const REFRESH: u64 = 60;
        const HARD_DEADLINE: u64 = 90;

        // Bridge the source clock to the Tokio paused clock so both layers see
        // identical time when tokio::time::advance() is called.
        let t0_instant = tokio::time::Instant::now();
        let t0_utc = chrono::Utc::now(); // stable: paused runtime
        let t0_instant_b = t0_instant;
        let t0_utc_b = t0_utc;
        let now_fn: Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync> =
            Arc::new(move || {
                let elapsed_secs = tokio::time::Instant::now()
                    .duration_since(t0_instant_b)
                    .as_secs() as i64;
                t0_utc_b
                    + chrono::Duration::try_seconds(elapsed_secs)
                        .unwrap_or(chrono::Duration::zero())
            });

        // Five responses: [ok, fail, fail, fail, ok] — see sequence above.
        let fetcher = ScriptedJwksFetcher::new([
            Ok(test_jwks("key-b1")),
            Err(JwksFetchError::NetworkError),
            Err(JwksFetchError::NetworkError),
            Err(JwksFetchError::NetworkError),
            Ok(test_jwks("key-b2")),
        ]);
        let fetcher_count = Arc::clone(&fetcher.call_count);

        let source = Arc::new(
            ProductionJwksSource::new_with_clock(
                vec![make_source_config(ISSUER, REFRESH, HARD_DEADLINE)],
                fetcher,
                Arc::clone(&now_fn),
            )
            .expect("valid source"),
        );

        // ── T=0: warm the cache ─────────────────────────────────────────────
        // Direct call: source sees T=0, no snapshot → fetch response[0]=ok → Some.
        let snap_before = source.get_snapshot(ISSUER).await.expect("initial snapshot");
        let generation_before = snap_before.generation();
        assert_eq!(
            fetcher_count.load(Ordering::SeqCst),
            1,
            "composition B: one fetch for initial warm (response[0]=ok)"
        );

        // ── T=61: stale direct call (Claims 1+2) ───────────────────────────
        // Age = 61 >= 60 → stale → fetch response[1]=fail.
        // Snapshot still live (T=61 < hard_deadline=T=90) → Some returned.
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;

        let snap_after_fail = source.get_snapshot(ISSUER).await;

        // Claim 1: failed refresh at T=61 still returns the previous live snapshot.
        assert!(
            snap_after_fail.is_some(),
            "composition B: failed refresh at T=61 MUST still serve the cached snapshot \
             (T=61 < hard_deadline T=90). \
             Falsifying mutation: clear snapshot on failure → None at T=61."
        );
        assert_eq!(
            fetcher_count.load(Ordering::SeqCst),
            2,
            "composition B: second fetch attempted (response[1]=fail)"
        );

        // Claim 2: generation unchanged (no new snapshot committed on failure).
        let generation_after_fail = snap_after_fail.unwrap().generation();
        assert_eq!(
            generation_before, generation_after_fail,
            "composition B: fetch failure MUST NOT advance the snapshot generation — \
             the cached snapshot is unchanged. \
             Falsifying mutation: commit a new snapshot on failure → generation changes."
        );

        // ── T=61: spawn timer loop ──────────────────────────────────────────
        // Spawned at T=61; timer records `last = T=61`. First callback due at T=121.
        //
        // The timer callback calls source.get_snapshot() and returns its is_some().
        // At T=121 (past hard_deadline T=90) it must return false (snapshot absent).
        let callback_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let callback_count_task = Arc::clone(&callback_count);
        let callback_returned_false = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let callback_returned_false_task = Arc::clone(&callback_returned_false);

        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let source_task = Arc::clone(&source);

        let task = tokio::spawn(async move {
            nip_fi_jwks_refresh_loop(
                vec![(ISSUER.to_owned(), REFRESH, true)],
                move |iss| {
                    let s = Arc::clone(&source_task);
                    let iss = iss.to_owned();
                    let ctr = Arc::clone(&callback_count_task);
                    let flag = Arc::clone(&callback_returned_false_task);
                    Box::pin(async move {
                        let result = s.get_snapshot(&iss).await.is_some();
                        if !result {
                            flag.store(true, Ordering::SeqCst);
                        }
                        ctr.fetch_add(1, Ordering::SeqCst);
                        result
                    })
                },
                cancel_task,
            )
            .await;
        });

        // Yield once so the spawned task initializes and records `last = T=61`.
        tokio::task::yield_now().await;

        // ── Advance to T=122 ────────────────────────────────────────────────
        // Timer is due at T=121 (last=T=61, next=T=61+60=T=121 ≤ T=122), but
        // `tokio::time::advance` jumps to T=122 before the task runs, so the
        // callback observes T=122 > hard_deadline=T=90 → snapshot cleared →
        // fetch response[2]=fail → None. Callback returns false.
        // callback_returned_false=true. callback_count=1.
        //
        // Falsifying mutation: extend deadline to T=61+90=T=151 on failure.
        // At T=122: T=122 < T=151 → snapshot NOT cleared; age_secs=122-61=61 >= 60
        // → stale → fetch response[2]=fail → snapshot not cleared (still live) → Some.
        // Callback returns true → callback_returned_false stays false → assertion fires.
        tokio::time::advance(Duration::from_secs(61)).await; // T=61 → T=122
                                                             // Bounded yield: let the spawned timer task run its callback (observed at T=122).
                                                             // At most 10_000 yields; if the callback never fires this diagnostic fails
                                                             // rather than hanging forever.  A virtual tokio::time::timeout would also
                                                             // create a fake timer that never fires while the clock is paused — hence
                                                             // the explicit iteration bound.
        for i in 0..10_000usize {
            if callback_count.load(Ordering::SeqCst) >= 1 {
                break;
            }
            if i == 9_999 {
                panic!(
                    "composition B: callback_count never reached 1 after 10_000 yields. \
                     The spawned refresh loop task may have panicked or stalled."
                );
            }
            tokio::task::yield_now().await;
        }

        // Claim 3 via timer: callback_returned_false proves the timer observed None.
        assert!(
            callback_returned_false.load(Ordering::SeqCst),
            "composition B: timer callback at T=122 MUST return false (source returns None \
             when snapshot is past hard_deadline=T=90 and fetch keeps failing). \
             Falsifying mutation: extend deadline on failure (T=61+90=T=151) → \
             snapshot still live at T=122 → callback returns true → this assertion fires."
        );

        cancel.cancel();
        task.await.expect("refresh loop task");

        // ── Claim 3 via direct source call ──────────────────────────────────
        // T=122: past hard_deadline=T=90 → snapshot cleared → fetch response[3]=fail → None.
        // Confirms the source still returns None after the timer observed expiry.
        let snap_at_expiry = source.get_snapshot(ISSUER).await;
        assert!(
            snap_at_expiry.is_none(),
            "composition B: at T=122 (past hard_deadline T=90), get_snapshot MUST return None. \
             Snapshot must be cleared and continuing fetch failure cannot revive it. \
             Falsifying mutation: extend deadline on failure → snapshot live at T=122 → Some."
        );
        assert_eq!(
            fetcher_count.load(Ordering::SeqCst),
            4, // warm(1) + stale-fail(2) + timer-expiry(3) + direct-expiry(4)
            "composition B: fourth fetch at T=122 (direct expiry verification, response[3]=fail)"
        );

        // ── Claim 4: recovery ────────────────────────────────────────────────
        // Advance to T=123 (still past hard_deadline=T=90, snapshot absent).
        // get_snapshot forces a fetch → response[4]=ok → Some.
        tokio::time::advance(Duration::from_secs(1)).await; // T=122 → T=123
        tokio::task::yield_now().await;
        let snap_after_recovery = source.get_snapshot(ISSUER).await;
        assert!(
            snap_after_recovery.is_some(),
            "composition B: recovery fetch at T=123 MUST return a new snapshot \
             (response[4]=ok). \
             Falsifying mutation: make get_snapshot always return Some (never trigger a fetch) \
             → response[4]=ok never consumed → generation unchanged → assert_ne!(generation) \
             below fires."
        );
        assert_eq!(
            fetcher_count.load(Ordering::SeqCst),
            5,
            "composition B: fifth fetch at T=123 (recovery, response[4]=ok)"
        );
        let generation_after_recovery = snap_after_recovery.unwrap().generation();
        // New JWKS content "key-b2" ≠ "key-b1" → generation must have advanced.
        assert_ne!(
            generation_before, generation_after_recovery,
            "composition B: recovery fetch with different JWKS MUST advance the generation. \
             Falsifying mutation: never commit a new snapshot → generation unchanged."
        );
    }

    // ── Composition C: privacy — issuer URL must not appear in log output ────
    //
    // `ProductionJwksSource` logs `warn!(error = %err, ...)` on fetch failure
    // and the timer loop logs `warn!(issuer_index = idx, ...)` on no-snapshot.
    // The startup warm writers log `info!(issuer_index = idx, ...)` on success
    // and `warn!(issuer_index = idx, ...)` on failure.
    // None of these paths must echo the raw issuer URL or JWKS URI.
    //
    // This test drives four paths:
    //   1. `warm_nip_fi_jwks_snapshots()` success → startup `info!` (no URI).
    //   2. `warm_nip_fi_jwks_snapshots()` failure → startup `warn!` (no URI).
    //   3. `ProductionJwksSource::get_snapshot()` fetch fail →
    //      library `warn!(error = %err, "nip-fi jwks fetch failed...")` (no URI).
    //   4. `nip_fi_jwks_refresh_loop` no-snapshot →
    //      `warn!(issuer_index = idx, "NIP-FI: background JWKS refresh returned no snapshot")`
    //      (no URI). Requires source clock past hard_deadline so get_snapshot
    //      returns None (snapshot cleared) and the callback returns false.
    //
    // Falsifying mutation (timer path): add `issuer_uri = config.contract.jwks_uri()`
    // to any warn! → sentinel appears in captured output → assertion fires.
    //
    // Clock design: both layers share a single paused Tokio clock.
    //   - `nip_fi_jwks_refresh_loop` uses `tokio::time::sleep_until` and
    //     `tokio::time::Instant::now()` — controlled by `start_paused` runtime.
    //   - `ProductionJwksSource` uses an injected `now_fn` — bridged to the
    //     same paused Tokio clock via `t0_instant` / `t0_utc` offsets so both
    //     layers observe the same time when Tokio time is advanced.
    //
    // Sequence (all times are Tokio-paused clock offsets from T=0):
    //   T=0:  spawn timer loop; yield so it records `last = Instant::now() = T0`.
    //         First callback due at T=60.
    //   T=0:  warm (paths 1+2) consumes responses[0]=ok, [1]=fail.
    //         Snapshot for issuer_ok: fetched_at=T0, hard_deadline=T90.
    //         All subsequent fetcher calls return NetworkError (queue exhausted).
    //   T=61: advance Tokio → timer due at T=60 runs at T=61 (still live: T61 < T90,
    //         stale age=61 → fetch → NetworkError → live snapshot returned; post-fetch
    //         last=T61).
    //         Path 3 direct call at T=61: same result → fetch-fail warn! ✓.
    //   T=121 (T=61+60): advance Tokio → timer fires at T=121 (second fire:
    //         last=T61, next_due=T121). Source clock at T=121: now=T121 > deadline=T90
    //         → snapshot cleared → fetch fails → None → callback returns false →
    //         path-4 warn! ✓. Wait for callback count >= 2 then cancel.
    //
    // Falsifying mutation (path 4): bridge now_fn to a fixed clock at T=61 →
    // at timer-fire T=121, source sees T=61 < T=90 → snapshot live → callback
    // returns true → no warn! → path-4 assertion fails.
    //
    // Uses `#[test]` + manual runtime so `with_default` wraps all async execution.
    #[test]
    fn composition_log_does_not_leak_issuer_url() {
        use std::io::Write;

        // Sentinel must be lowercase: JwksSourceContract::new() canonicalizes
        // the URI and lowercases the host component. An uppercase sentinel would
        // never match the canonicalized output even when the URI leaks.
        const SENTINEL: &str = "sentinel-issuer-url-9f4e2b1a";
        const REFRESH: u64 = 60;
        const HARD_DEADLINE: u64 = 90;

        // Two issuers: one warm-success, one warm-fail.
        let issuer_ok = format!("https://{SENTINEL}.ok.example.invalid");
        let issuer_fail = format!("https://{SENTINEL}.fail.example.invalid");
        let jwks_uri_ok = format!("https://{SENTINEL}.cdn-ok.example.invalid/jwks.json");
        let jwks_uri_fail = format!("https://{SENTINEL}.cdn-fail.example.invalid/jwks.json");

        // Capture log output.
        let buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        #[derive(Clone)]
        struct MakeCapturing(Arc<std::sync::Mutex<Vec<u8>>>);
        struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for CapturingWriter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for MakeCapturing {
            type Writer = CapturingWriter;
            fn make_writer(&'a self) -> CapturingWriter {
                CapturingWriter(Arc::clone(&self.0))
            }
        }
        let subscriber = tracing_subscriber::fmt()
            .with_writer(MakeCapturing(Arc::clone(&buf)))
            .with_ansi(false)
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .expect("runtime");

            rt.block_on(async {
                // Anchor the source clock to Tokio's paused time.
                // Both layers (timer loop + source) share this clock:
                // advancing Tokio time drives the source clock identically.
                let t0_instant = tokio::time::Instant::now();
                let t0_utc = chrono::Utc::now(); // stable: paused runtime
                let t0_instant_c = t0_instant;
                let t0_utc_c = t0_utc;
                let now_fn: Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync> =
                    Arc::new(move || {
                        let elapsed_secs = tokio::time::Instant::now()
                            .duration_since(t0_instant_c)
                            .as_secs() as i64;
                        t0_utc_c
                            + chrono::Duration::try_seconds(elapsed_secs)
                                .unwrap_or(chrono::Duration::zero())
                    });

                // Queue: [warm-ok, warm-fail]; all subsequent calls → NetworkError.
                let fetcher = ScriptedJwksFetcher::new([
                    Ok(r#"{"keys":[{"kty":"EC","crv":"P-256","x":"f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU","y":"x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0","use":"sig","alg":"ES256","kid":"k1"}]}"#.to_string()),
                    Err(JwksFetchError::NetworkError),
                ]);

                let source = Arc::new(
                    ProductionJwksSource::new_with_clock(
                        vec![
                            IssuerJwksConfig {
                                issuer: issuer_ok.clone(),
                                contract: JwksSourceContract::new(
                                    jwks_uri_ok.clone(),
                                    REFRESH,
                                    HARD_DEADLINE,
                                )
                                .expect("valid test contract"),
                            },
                            IssuerJwksConfig {
                                issuer: issuer_fail.clone(),
                                contract: JwksSourceContract::new(
                                    jwks_uri_fail.clone(),
                                    REFRESH,
                                    HARD_DEADLINE,
                                )
                                .expect("valid test contract"),
                            },
                        ],
                        fetcher,
                        Arc::clone(&now_fn),
                    )
                    .expect("valid source"),
                );

                // Count callback completions so we know when path 4 has fired.
                // Callback 1 (at T=61): snapshot live → true (no warn!).
                // Callback 2 (at T=121): snapshot past deadline → false → path-4 warn!.
                let callback_count =
                    Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let callback_count_task = Arc::clone(&callback_count);

                // Spawn timer loop at T=0. `last = Instant::now() = T0`.
                // First callback due at T=60 (runs at T=61); second at T=121 (post-fetch
                // last=T61).
                let cancel = tokio_util::sync::CancellationToken::new();
                let cancel_task = cancel.clone();
                let source_task = Arc::clone(&source);
                let issuer_task = issuer_ok.clone();
                let task = tokio::spawn(async move {
                    nip_fi_jwks_refresh_loop(
                        vec![(issuer_task.clone(), REFRESH, true)],
                        move |iss| {
                            let s = Arc::clone(&source_task);
                            let iss = iss.to_owned();
                            let ctr = Arc::clone(&callback_count_task);
                            Box::pin(async move {
                                let result = s.get_snapshot(&iss).await.is_some();
                                ctr.fetch_add(1, Ordering::SeqCst);
                                result
                            })
                        },
                        cancel_task,
                    )
                    .await;
                });

                // Yield once: spawned task initializes, records `last = T0`.
                tokio::task::yield_now().await;

                // Paths 1+2: startup warm writers.
                // Consumes responses[0]=ok (issuer_ok) and [1]=fail (issuer_fail).
                // Emits:  info!(issuer_index=0, "NIP-FI: JWKS snapshot warmed")
                //         warn!(issuer_index=1, "NIP-FI: JWKS warm failed…")
                // After warm: issuer_ok snapshot has fetched_at=T0, hard_deadline=T0+90.
                // Queue exhausted; all subsequent fetcher calls → NetworkError.
                let issuer_ids = vec![issuer_ok.clone(), issuer_fail.clone()];
                warm_nip_fi_jwks_snapshots(&*source, &issuer_ids).await;

                // Path 3: library fetch-fail warn!.
                // Advance to T=61 (past refresh interval=60, before hard_deadline=90).
                // During the advance, the timer fires at T=60 but resolves at T=61:
                //   source clock=T61, age=61 >= 60 → stale → fetch → NetworkError
                //   → fetch-fail warn! [path 3 precursor] → live snapshot returned
                //   → callback 1 returns true (no path-4 warn!); last=T61.
                // Then path 3 direct call at T=61 also produces fetch-fail warn! ✓.
                tokio::time::advance(std::time::Duration::from_secs(61)).await;
                // Bounded yield: allow the T=60 timer callback to run.
                for i in 0..10_000usize {
                    if callback_count.load(Ordering::SeqCst) >= 1 {
                        break;
                    }
                    if i == 9_999 {
                        panic!(
                            "privacy C: callback_count never reached 1 after 10_000 yields at T=61. \
                             The spawned privacy timer task may have panicked or stalled."
                        );
                    }
                    tokio::task::yield_now().await;
                }
                // Path 3: direct call; produces `warn!(error = %err, "nip-fi jwks fetch failed…")`.
                let _ = source.get_snapshot(&issuer_ok).await;

                // Path 4: timer loop no-snapshot warn!.
                // Advance from T=61 to T=121 (60 more seconds).
                // Timer fires at T=121 (post-fetch last=T61, next_due=T61+60=T121).
                // Source clock via now_fn = T=121 >= hard_deadline=T=90:
                //   → snapshot cleared
                //   → fetch fails (NetworkError) → None
                //   → callback 2 returns false
                //   → `warn!(issuer_index=idx, "NIP-FI: background JWKS refresh
                //       returned no snapshot")` ✓.
                //
                // Falsifying mutation: bridge now_fn to a fixed clock at T=61 →
                // at T=121 source sees T=61 < T=90 → snapshot live → callback true
                // → no warn! → path-4 assertion fires.
                tokio::time::advance(std::time::Duration::from_secs(60)).await;
                // Bounded yield: wait for callback 2 (count >= 2) to confirm path-4 has run.
                for i in 0..10_000usize {
                    if callback_count.load(Ordering::SeqCst) >= 2 {
                        break;
                    }
                    if i == 9_999 {
                        panic!(
                            "privacy C: callback_count never reached 2 after 10_000 yields at T=121. \
                             The spawned privacy timer task may have panicked or stalled."
                        );
                    }
                    tokio::task::yield_now().await;
                }
                cancel.cancel();
                let _ = task.await;
            });
        });

        let captured = String::from_utf8(buf.lock().unwrap().clone()).unwrap_or_default();

        // Assert startup warm-success was captured (path 1).
        assert!(
            captured.contains("JWKS snapshot warmed"),
            "Expected info! 'NIP-FI: JWKS snapshot warmed' from startup warm success path. \
             Captured (first 500 chars):\n{}",
            &captured[..captured.len().min(500)]
        );
        // Assert startup warm-fail was captured (path 2).
        assert!(
            captured.contains("JWKS warm failed"),
            "Expected warn! 'NIP-FI: JWKS warm failed' from startup warm failure path. \
             Captured (first 500 chars):\n{}",
            &captured[..captured.len().min(500)]
        );
        // Assert library fetch-fail warn! was captured (path 3).
        // Fired by the T=60 timer callback and/or the T=61 direct call — either path
        // produces `warn!(error = %err, "nip-fi jwks fetch failed…")`.
        assert!(
            captured.contains("nip-fi jwks fetch failed"),
            "Expected warn! 'nip-fi jwks fetch failed' from ProductionJwksSource. \
             The log capture infrastructure may be broken. \
             Captured (first 500 chars):\n{}",
            &captured[..captured.len().min(500)]
        );
        // Assert timer background warn! was captured (path 4).
        // Fired by callback 2 at Tokio T=121: source clock T=121 > deadline T=90
        // → get_snapshot returns None → callback returns false → warn! emitted.
        //
        // Falsifying mutation: bridge now_fn to a fixed T=61 clock →
        // source at T=121 still sees T=61 < T=90 → snapshot live → callback true
        // → no warn! → this assertion fails.
        assert!(
            captured.contains("background JWKS refresh returned no snapshot"),
            "Expected timer warn! 'NIP-FI: background JWKS refresh returned no snapshot'. \
             Fired when callback 2 (Tokio T=121) finds source clock T=121 > hard_deadline T=90. \
             Captured (first 500 chars):\n{}",
            &captured[..captured.len().min(500)]
        );
        // Assert no sentinel in any log output.
        assert!(
            !captured.contains(SENTINEL),
            "NIP-FI logs MUST NOT contain the raw issuer URL or JWKS URI. \
             Sentinel '{SENTINEL}' found in captured output. \
             Falsifying mutation: add issuer_uri to any warn! call → sentinel appears.\n\
             Captured (first 500 chars):\n{}",
            &captured[..captured.len().min(500)]
        );
    }
}

/// Load the environment once; config and settings both read this snapshot.
fn load_config() -> Result<
    (Arc<buzz_relay::settings::registry::EnvSnapshot>, Config),
    buzz_relay::config::ConfigError,
> {
    let env = buzz_relay::config::load_env()?;
    let config = Config::from_snapshot(&env)?;
    Ok((env, config))
}

/// Read the live indexer settings at the start of each indexer pass, or
/// nothing while the flag provider has not initialized.
fn search_indexer_flags_getter(
    feature_flags: &Arc<buzz_relay::settings::provider::FeatureFlags>,
) -> buzz_search::indexer::IndexerFlagsGetter {
    use settings::{SEARCH_BACKFILL_ENABLED, SEARCH_INDEXER_ENABLED, SEARCH_INDEXER_WORKER_LIMIT};
    let flags = Arc::clone(feature_flags);
    Arc::new(move || {
        let settings = flags.settings();
        if !settings.provider_initialized() {
            return None;
        }
        let context = buzz_relay::settings::flags::EvaluationContext::for_process();
        Some(buzz_search::indexer::IndexerFlags {
            indexing: settings.get(&SEARCH_INDEXER_ENABLED, &context),
            backfill: settings.get(&SEARCH_BACKFILL_ENABLED, &context),
            workers: settings.get(&SEARCH_INDEXER_WORKER_LIMIT, &context),
        })
    })
}

/// Read the live search backend mode and shadow sample percent on each query.
fn search_backend_getter(
    feature_flags: &Arc<buzz_relay::settings::provider::FeatureFlags>,
) -> buzz_search::BackendGetter {
    use settings::{SEARCH_BACKEND_MODE, SEARCH_SHADOW_SAMPLE_PERCENT};
    let flags = Arc::clone(feature_flags);
    Arc::new(move || {
        let context = buzz_relay::settings::flags::EvaluationContext::for_process();
        let settings = flags.settings();
        (
            settings.get(&SEARCH_BACKEND_MODE, &context).0,
            settings.get(&SEARCH_SHADOW_SAMPLE_PERCENT, &context),
        )
    })
}
