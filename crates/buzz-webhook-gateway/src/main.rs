mod postgres;

use std::{io, time::Duration};

use anyhow::Context;
use buzz_webhook_gateway::router;
use tokio::{net::TcpListener, sync::oneshot};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let addr = std::env::var("BUZZ_WEBHOOK_LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let private_addr =
        std::env::var("BUZZ_WEBHOOK_PRIVATE_ADDR").unwrap_or_else(|_| "0.0.0.0:8081".into());
    let database_url = std::env::var("DATABASE_URL").context("reading DATABASE_URL")?;
    let pool = postgres::connect(&database_url)
        .await
        .context("connecting to the webhook gateway database")?;

    let public_listener = TcpListener::bind(addr)
        .await
        .context("binding public listener")?;
    let private_listener = TcpListener::bind(private_addr)
        .await
        .context("binding private listener")?;
    let draining = CancellationToken::new();
    let (public, private) = router(pool, draining.clone());
    let (public_done, wait_for_public) = oneshot::channel();
    let serve_public = async {
        let result = axum::serve(public_listener, public)
            .with_graceful_shutdown(draining.clone().cancelled_owned())
            .await;
        let _ = public_done.send(());
        result
    };
    let serve_private = axum::serve(private_listener, private).with_graceful_shutdown(async {
        let _ = wait_for_public.await;
    });
    let servers = async { tokio::try_join!(serve_public, serve_private) };
    tokio::pin!(servers);
    tokio::select! {
        result = &mut servers => { result?; }
        signal = shutdown_signal() => {
            signal?;
            draining.cancel();
            tokio::time::timeout(Duration::from_secs(30), servers)
                .await.context("timed out draining gateway listeners")??;
        }
    }
    Ok(())
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
