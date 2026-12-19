//! Shared outbound HTTP client builder with safe defaults.
//!
//! Raw `reqwest::Client::new()`, `reqwest::get()`, and `reqwest::Client::builder()`
//! are banned in production code by `clippy.toml` because `reqwest`'s defaults
//! follow up to 10 redirects and set no timeouts. Use [`client_builder`] so every
//! outbound client starts with bounded connect/request timeouts and
//! [`reqwest::redirect::Policy::none()`].

use std::time::Duration;

/// Default total request timeout applied by [`client_builder`].
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default TCP/TLS connect timeout applied by [`client_builder`].
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Returns a [`reqwest::ClientBuilder`] preconfigured with safe outbound defaults:
///
/// - [`DEFAULT_CONNECT_TIMEOUT`] (10s) connect timeout
/// - [`DEFAULT_TIMEOUT`] (30s) total request timeout
/// - [`reqwest::redirect::Policy::none()`] so auth headers and signed proofs
///   are never replayed to a redirect target
///
/// Callers may override `.timeout()`, `.connect_timeout()`, or `.redirect()`
/// when a specific endpoint requires different bounds.
pub fn client_builder() -> reqwest::ClientBuilder {
    client_builder_with_timeouts(DEFAULT_CONNECT_TIMEOUT, DEFAULT_TIMEOUT)
}

#[expect(
    clippy::disallowed_methods,
    reason = "centralized HTTP client builder that sets safe timeouts and redirect policy"
)]
fn client_builder_with_timeouts(
    connect_timeout: Duration,
    timeout: Duration,
) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn client_builder_does_not_follow_redirects() {
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_task = Arc::clone(&target_hits);
        let target_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = target_listener.accept().await {
                target_hits_task.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let redirect_task = tokio::spawn(async move {
            let (mut stream, _) = redirect_listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = client_builder()
            .build()
            .expect("default HTTP client builder must build");
        let resp = client
            .get(format!("http://{redirect_addr}/start"))
            .send()
            .await
            .expect("302 response should be returned without following");

        assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must not be contacted"
        );

        redirect_task.await.unwrap();
        target_task.abort();
    }

    #[tokio::test]
    async fn client_builder_enforces_request_timeout() {
        assert!(DEFAULT_CONNECT_TIMEOUT > Duration::ZERO);
        assert!(DEFAULT_TIMEOUT > Duration::ZERO);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            let _ = done_rx.await;
        });

        let client =
            client_builder_with_timeouts(Duration::from_secs(1), Duration::from_millis(100))
                .build()
                .expect("client builder with short timeout must build");

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.get(format!("http://{addr}/stall")).send(),
        )
        .await
        .expect("client request timeout should fire well before outer guard");

        let err = result.expect_err("stalled server must fail with timeout");
        assert!(err.is_timeout(), "expected timeout error, got: {err:?}");

        let _ = done_tx.send(());
        let _ = server_task.await;
    }
}
