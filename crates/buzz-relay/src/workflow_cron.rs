use std::{panic::AssertUnwindSafe, time::Duration};

use futures_util::FutureExt;
use tokio_util::sync::CancellationToken;

/// Run one loop at a time. Let it observe shutdown at safe points rather
/// than dropping it between claiming a scheduled fire and dispatching it.
pub(super) async fn supervise(
    mut run: impl AsyncFnMut(&CancellationToken),
    cancel: CancellationToken,
) {
    let mut retry_secs = 1;
    while !cancel.is_cancelled() {
        let reason = match AssertUnwindSafe(run(&cancel)).catch_unwind().await {
            Ok(()) if cancel.is_cancelled() => return,
            Ok(()) => "returned",
            Err(_) => "panicked",
        };
        tracing::error!(
            reason,
            retry_secs,
            "Workflow cron loop exited unexpectedly, restarting"
        );
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_secs(retry_secs)) => {}
        }
        retry_secs = (retry_secs * 2).min(60);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use futures_util::poll;
    use tokio::time::advance;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn panic_restarts_one_loop_and_shutdown_lets_it_finish() {
        let cancel = CancellationToken::new();
        let finished = Cell::new(false);
        let starts = Cell::new(0);
        let supervisor = supervise(
            async |stop| {
                starts.set(starts.get() + 1);
                if starts.get() == 1 {
                    panic!("simulated cron panic");
                }
                stop.cancelled().await;
                finished.set(true);
            },
            cancel.clone(),
        );
        tokio::pin!(supervisor);

        assert!(poll!(&mut supervisor).is_pending());
        assert_eq!(starts.get(), 1);
        advance(Duration::from_secs(1)).await;
        assert!(poll!(&mut supervisor).is_pending());
        assert_eq!(starts.get(), 2);

        advance(Duration::from_secs(120)).await;
        assert!(poll!(&mut supervisor).is_pending());
        assert_eq!(starts.get(), 2);
        assert!(!finished.get());
        cancel.cancel();
        assert!(poll!(&mut supervisor).is_ready());
        assert!(finished.get());
        assert_eq!(starts.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn unexpected_returns_back_off_to_one_minute_and_shutdown_interrupts_sleep() {
        let cancel = CancellationToken::new();
        let starts = Cell::new(0);
        let supervisor = supervise(async |_| starts.set(starts.get() + 1), cancel.clone());
        tokio::pin!(supervisor);

        assert!(poll!(&mut supervisor).is_pending());
        for (i, delay) in [1, 2, 4, 8, 16, 32, 60, 60].into_iter().enumerate() {
            advance(Duration::from_secs(delay) - Duration::from_millis(1)).await;
            assert!(poll!(&mut supervisor).is_pending());
            assert_eq!(starts.get(), i + 1);
            advance(Duration::from_millis(1)).await;
            assert!(poll!(&mut supervisor).is_pending());
            assert_eq!(starts.get(), i + 2);
        }
        cancel.cancel();
        assert!(poll!(&mut supervisor).is_ready());
        assert_eq!(starts.get(), 9);
    }
}
