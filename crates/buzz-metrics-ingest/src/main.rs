//! Standalone client telemetry accessory. No relay event storage or tenant configuration.
#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

mod config;
mod metrics;
mod schema;
mod server;
mod sink;
mod store;

use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn install_crypto_provider() {
    let _already_installed = rustls::crypto::ring::default_provider().install_default();
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    install_crypto_provider();
    // Do not install an HTTP access logger or enable dependency debug logging:
    // request URLs, headers, signer keys and raw records are never diagnostics.
    tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::INFO)
        .init();
    let config = config::Config::from_env()?;
    let shared_port = config.admin_bind == Some(config.bind);
    let public = tokio::net::TcpListener::bind(config.bind).await?;
    let admin = match config.admin_bind {
        Some(address) if !shared_port => Some(tokio::net::TcpListener::bind(address).await?),
        _ => None,
    };
    let store = store::AdmissionStore::configured(&config).await?;
    let mode = store.mode();
    let app = server::App::new(config, store)?;
    let cancellation = CancellationToken::new();
    let public_cancel = cancellation.clone();
    let admin_cancel = cancellation.clone();
    let public_router = server::public(app.clone());
    let admin_router = server::admin(app);
    let services = async {
        tokio::try_join!(
            async {
                axum::serve(
                    public,
                    public_router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(public_cancel.cancelled_owned())
                .await
            },
            async {
                if let Some(admin) = admin {
                    axum::serve(admin, admin_router)
                        .with_graceful_shutdown(admin_cancel.cancelled_owned())
                        .await
                } else {
                    admin_cancel.cancelled_owned().await;
                    Ok(())
                }
            },
        )
        .map(|_| ())
    };
    tokio::pin!(services);
    tracing::info!(
        admission_mode = mode,
        internal_routes_on_ingest_port = shared_port,
        "metrics ingest listeners started"
    );
    tokio::select! {
        result = &mut services => result?,
        signal = shutdown_signal() => {
            cancellation.cancel();
            let drained = tokio::time::timeout(Duration::from_secs(12), services).await;
            signal?;
            drained.map_err(|_| "shutdown drain timed out")??;
        }
    }
    Ok(())
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { result = tokio::signal::ctrl_c() => result, _ = term.recv() => Ok(()) }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
