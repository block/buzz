use anyhow::Context;
use buzz_webhook_gateway::{
    channel_subscriptions::ChannelSubscriptions,
    config::Config,
    fanout::Fanout,
    forwarder::Forwarder,
    http::IntakeLimits,
    postgres::PostgresStore,
    private_router,
    relay_client::NetworkRelayClient,
    router,
    secrets::SecretKeyring,
    signer::{GatewayKeySigner, MessageSigner},
    store::Store,
    AppState,
};
use std::future::IntoFuture;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

/// By default keep audit events, gateway warnings and dependency errors.
fn log_env_filter(rust_log: Option<&str>) -> EnvFilter {
    EnvFilter::new(
        rust_log.unwrap_or("error,buzz_webhook_gateway=warn,buzz_webhook_gateway::audit=info"),
    )
}

/// Both ring and aws-lc-rs are compiled in, so rustls cannot choose a
/// process-wide provider and the first TLS connection would panic.
fn install_crypto_provider() {
    let _already_installed = rustls::crypto::ring::default_provider().install_default();
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    install_crypto_provider();
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(log_env_filter(std::env::var("RUST_LOG").ok().as_deref()))
        .init();
    if std::env::args().nth(1).as_deref() == Some("--migrate-only") {
        let database_url = std::env::var("DATABASE_URL")?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&database_url)
            .await?;
        let runtime_role = std::env::var("BUZZ_WEBHOOK_RUNTIME_DATABASE_ROLE")?;
        PostgresStore::apply_migrations_and_grants(&pool, &runtime_role).await?;
        return Ok(());
    }
    let c = Config::from_env()?;
    let metrics_handle = buzz_webhook_gateway::metrics::install()?;
    let secrets = Arc::new(SecretKeyring::from_config(&c.secret_keyring)?);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(20)
        .connect(&c.database_url)
        .await?;
    let store = Arc::new(PostgresStore::new(pool));
    store
        .reap_expired(chrono::Utc::now(), c.retention_days)
        .await?;
    let reaper_store = Arc::clone(&store);
    let retention_days = c.retention_days;
    let reaper = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
        interval.tick().await;
        loop {
            interval.tick().await;
            if reaper_store
                .reap_expired(chrono::Utc::now(), retention_days)
                .await
                .is_err()
            {
                buzz_webhook_gateway::metrics::record_reaper_failure();
                tracing::warn!("webhook gateway retention reaper failed");
            }
        }
    });
    let retry_max_age = chrono::Duration::seconds(c.retry_max_age_seconds);
    let remote =
        c.signer_url
            .map(|url| {
                buzz_webhook_gateway::remote_signer::RemoteSigner::new(url, c.signer_assertions)
                    .map(|signer| {
                        signer
                            .with_auth_scheme(c.relay_auth_scheme)
                            .with_relay_ws_connect_addr(c.relay_ws_connect_addr)
                    })
            })
            .transpose()?;
    let signer: Arc<dyn MessageSigner> = Arc::new(GatewayKeySigner::configured(
        c.signing_keys.clone(),
        remote.clone(),
    ));
    let subscriptions = Arc::new(
        ChannelSubscriptions::new(c.relay_scheme, Arc::clone(&signer))
            .with_auth_scheme(c.relay_auth_scheme),
    );
    let fanout = Fanout::new(
        Arc::clone(&store) as Arc<dyn Store>,
        subscriptions,
        c.forward_concurrency,
        retry_max_age,
    );
    let fanout = if let Some((integration, relay_pubkey)) = c.channel_names_integration {
        fanout.with_channel_names(Arc::new(
            buzz_webhook_gateway::channel_names::ChannelNames::new(
                store.pool().clone(),
                Arc::clone(&signer),
                c.relay_scheme,
                c.relay_auth_scheme,
                integration,
                relay_pubkey,
            ),
        ))
    } else {
        fanout
    };
    let fanout = tokio::spawn(fanout.run());
    let forwarder = tokio::spawn(
        Forwarder {
            store: Arc::clone(&store) as Arc<dyn Store>,
            client: Arc::new(NetworkRelayClient::new()?.with_auth_scheme(c.relay_auth_scheme)),
            signer: Arc::clone(&signer),
            scheme: c.relay_scheme,
            concurrency: c.forward_concurrency,
            retry_max_age,
            now: chrono::Utc::now,
        }
        .run(),
    );
    let draining = CancellationToken::new();
    let user_management = if c.management_origins.is_empty() {
        None
    } else {
        use buzz_webhook_gateway::management::user::UserManagement;
        Some(Arc::new(
            UserManagement::new(c.management_origins, c.relay_scheme, signer)?
                .with_auth_scheme(c.relay_auth_scheme)
                .with_shared_sources(c.shared_sources),
        ))
    };
    let state = AppState {
        store,
        user_management,
        secrets,
        intake: IntakeLimits {
            max_body_bytes: c.max_body_bytes,
            concurrency: c.intake_concurrency,
            timeout: std::time::Duration::from_millis(c.intake_timeout_ms),
            timestamp_tolerance_seconds: c.timestamp_tolerance_seconds,
        },
        rate_limit_per_minute: c.rate_limit_per_minute,
        now: chrono::Utc::now,
        draining: draining.clone(),
        public_scheme: c.public_scheme,
        public_host: c.public_host.map(Arc::from),
        provider_hosts: Arc::new(c.provider_hosts),
    };
    let public = router(state.clone());
    let private = private_router(state, metrics_handle, c.deletion_authority);
    let public_listener = tokio::net::TcpListener::bind(c.listen_addr).await?;
    let private_listener = tokio::net::TcpListener::bind(c.private_addr).await?;
    let (public_done, wait_for_public) = tokio::sync::oneshot::channel();
    let serve_public = async {
        let result = axum::serve(public_listener, public)
            .with_graceful_shutdown(draining.clone().cancelled_owned())
            .await;
        let _ = public_done.send(());
        result
    };
    let serve_private = axum::serve(private_listener, private)
        .with_graceful_shutdown(async {
            let _ = wait_for_public.await;
        })
        .into_future();
    let server = async { tokio::try_join!(serve_public, serve_private) };
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => { result?; },
        signal = shutdown_signal() => {
            signal?;
            draining.cancel();
            tokio::time::timeout(Duration::from_secs(30), server)
                .await.context("timed out draining the gateway listeners")??;
        }
    }
    fanout.abort();
    forwarder.abort();
    reaper.abort();
    Ok(())
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! { r = tokio::signal::ctrl_c() => r, _ = term.recv() => Ok(()) }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[cfg(test)]
mod tests {
    use super::log_env_filter;
    use std::sync::{Arc, Mutex};

    #[test]
    fn startup_lets_rustls_build_a_client_config() {
        super::install_crypto_provider();
        // Panics when no process-wide provider is installed.
        let _config = rustls::ClientConfig::builder();
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn emitted(rust_log: Option<&str>) -> String {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(log_env_filter(rust_log))
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "buzz_webhook_gateway::audit", "audit-info");
            tracing::info!(target: "buzz_webhook_gateway", "gateway-info");
            tracing::warn!(target: "buzz_webhook_gateway", "gateway-warn");
            tracing::warn!(target: "sqlx", "dependency-warn");
            tracing::error!(target: "sqlx", "dependency-error");
        });
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    // The only test in this binary, so no other thread races tracing's
    // global callsite-interest cache.
    #[test]
    fn default_log_filter_keeps_gateway_warnings_and_dependency_errors() {
        let logs = emitted(None);
        assert!(logs.contains("audit-info"), "{logs}");
        assert!(logs.contains("gateway-warn"), "{logs}");
        assert!(logs.contains("dependency-error"), "{logs}");
        assert!(!logs.contains("gateway-info"), "{logs}");
        assert!(!logs.contains("dependency-warn"), "{logs}");
    }
}
