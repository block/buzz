//! Operator-tunable concurrency caps, re-read from feature flags while the
//! relay runs.
//!
//! Each cap is a [`ConcurrencyGate`] with a ceiling fixed at startup and an
//! integer flag evaluated in the process context:
//!
//! | Flag | Gate | Ceiling |
//! |------|------|---------|
//! | `buzz.relay.concurrency.history-reads` | subscription-history reads on the reader pool | the reader-pool share [`buzz_db`] reserves for history |
//! | `buzz.relay.concurrency.auth` | verified NIP-42 AUTH frames in their database checks | none |
//! | `buzz.relay.concurrency.strong-reads` | `"consistency": "strong"` HTTP reads on the writer pool | the writer-pool share [`buzz_db`] allows them |
//!
//! A positive value sets the limit, clamped to the ceiling; zero, a negative
//! value, or no value leaves the gate at its ceiling. A flag can therefore
//! only tighten a cap, never loosen one past what the relay starts with, and
//! a deleted flag or a provider that has not initialized puts every gate back
//! at its ceiling. Once LaunchDarkly has delivered values, they stay in force
//! through a later outage (the SDK serves its last-known data), so a cap
//! tightened during an incident is not lost when the provider connection
//! drops.
//! A lowered gate never cancels admitted work: it admits nothing new until
//! the count in flight falls under the new limit.
//!
//! The flags are re-read every [`REFRESH_INTERVAL`], so a change reaches every
//! pod within that interval plus the provider's own propagation delay, with no
//! restart. `buzz_concurrency_limit{gate}` reports each applied limit, with
//! `0` meaning no limit. A refresh that panics is logged and retried on the
//! next tick, so one bad evaluation cannot freeze the caps for the life of
//! the pod. See `docs/operator-concurrency-caps.md` for operating them.

use std::time::Duration;

use crate::settings::{flags::EvaluationContext, registry::Live};
use buzz_db::ConcurrencyGate;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::settings::provider::FeatureFlags;

/// How often the flags are re-read.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// One gate whose limit a flag controls.
#[derive(Clone, Debug)]
pub struct ManagedGate {
    name: &'static str,
    flag: &'static Live<i64>,
    gate: ConcurrencyGate,
}

impl ManagedGate {
    /// `gate`, controlled by `flag` and reported as `name`.
    pub fn new(name: &'static str, flag: &'static Live<i64>, gate: ConcurrencyGate) -> Self {
        Self { name, flag, gate }
    }
}

/// The relay's managed gates: history reads, AUTH and strong reads.
pub fn relay_gates(state: &crate::state::AppState) -> Vec<ManagedGate> {
    vec![
        ManagedGate::new(
            "history_reads",
            &crate::settings::HISTORY_READS_CAP,
            state.db.history_read_gate().clone(),
        ),
        ManagedGate::new("auth", &crate::settings::AUTH_CAP, state.auth_gate.clone()),
        ManagedGate::new(
            "strong_reads",
            &crate::settings::STRONG_READS_CAP,
            state.db.strong_read_gate().clone(),
        ),
    ]
}

/// The limit a flag value asks for on a gate with `ceiling`.
fn requested_limit(value: i64, ceiling: usize) -> usize {
    if value <= 0 {
        return ceiling;
    }
    usize::try_from(value).map_or(ceiling, |value| value.min(ceiling))
}

/// Evaluate every gate's flag once and apply the result.
pub fn apply(flags: &FeatureFlags, gates: &[ManagedGate]) {
    let context = EvaluationContext::for_process();
    for managed in gates {
        let ceiling = managed.gate.ceiling();
        let value = flags.settings().get(managed.flag, &context);
        let previous = managed.gate.limit();
        let applied = managed.gate.set_limit(requested_limit(value, ceiling));
        if applied != previous {
            info!(
                gate = managed.name,
                limit = applied,
                previous,
                ceiling,
                "concurrency limit changed"
            );
        }
        let reported = if applied >= tokio::sync::Semaphore::MAX_PERMITS {
            0.0
        } else {
            applied as f64
        };
        metrics::gauge!("buzz_concurrency_limit", "gate" => managed.name).set(reported);
    }
    flags.report();
}

/// Apply the flags every [`REFRESH_INTERVAL`] (the first time immediately)
/// until `cancel` fires. A panicking refresh is logged and counted
/// (`buzz_concurrency_limit_refresh_panics_total`), and the next tick tries
/// again.
pub async fn run(
    flags: std::sync::Arc<FeatureFlags>,
    gates: Vec<ManagedGate>,
    cancel: CancellationToken,
) {
    let mut interval = tokio::time::interval(REFRESH_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = interval.tick() => {
                let refresh = std::panic::AssertUnwindSafe(|| apply(&flags, &gates));
                if std::panic::catch_unwind(refresh).is_err() {
                    metrics::counter!("buzz_concurrency_limit_refresh_panics_total").increment(1);
                    error!("concurrency limit refresh panicked; retrying on the next tick");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::flags::FlagEvaluator;
    use std::sync::Arc;

    use crate::settings::{flags::FixedValues, flags::Value};

    use crate::settings::{AUTH_CAP, HISTORY_READS_CAP};

    fn set(values: &FixedValues, cap: &Live<i64>, value: Option<i64>) {
        values.set(cap.key, value.map(Value::Int));
    }

    #[test]
    fn flag_values_only_tighten_and_reset_to_the_ceiling() {
        let values = Arc::new(FixedValues::default());
        let flags = FeatureFlags::from_evaluator("test", values.clone());
        let history = ConcurrencyGate::new(20);
        let auth = ConcurrencyGate::unbounded();
        let gates = vec![
            ManagedGate::new("history_reads", &HISTORY_READS_CAP, history.clone()),
            ManagedGate::new("auth", &AUTH_CAP, auth.clone()),
        ];

        // Each row: the flag values, then the limits applied.
        let rows: [(Option<i64>, Option<i64>, usize, usize); 6] = [
            (None, None, 20, auth.ceiling()),
            (Some(8), Some(50), 8, 50),
            (Some(500), Some(i64::MAX), 20, auth.ceiling()),
            (Some(0), Some(-3), 20, auth.ceiling()),
            (Some(1), Some(1), 1, 1),
            (None, None, 20, auth.ceiling()),
        ];
        for (history_value, auth_value, history_limit, auth_limit) in rows {
            set(&values, &HISTORY_READS_CAP, history_value);
            set(&values, &AUTH_CAP, auth_value);
            apply(&flags, &gates);
            assert_eq!(history.limit(), history_limit, "history {history_value:?}");
            assert_eq!(auth.limit(), auth_limit, "auth {auth_value:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_refresh_loop_applies_changes_without_a_restart() {
        let values = Arc::new(FixedValues::default());
        let flags = Arc::new(FeatureFlags::from_evaluator("test", values.clone()));
        let gate = ConcurrencyGate::new(10);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run(
            flags,
            vec![ManagedGate::new(
                "history_reads",
                &crate::settings::HISTORY_READS_CAP,
                gate.clone(),
            )],
            cancel.clone(),
        ));

        set(&values, &HISTORY_READS_CAP, Some(3));
        tokio::time::sleep(REFRESH_INTERVAL + Duration::from_millis(1)).await;
        assert_eq!(gate.limit(), 3, "the next refresh applies the new value");

        set(&values, &HISTORY_READS_CAP, None);
        tokio::time::sleep(REFRESH_INTERVAL).await;
        assert_eq!(gate.limit(), 10, "removing the flag restores the ceiling");

        cancel.cancel();
        task.await.expect("the loop stops on cancel");
    }

    /// An evaluator that panics on its first `remaining_panics` calls, then
    /// reads a fixed value.
    struct PanicsFirst {
        remaining_panics: std::sync::atomic::AtomicUsize,
        value: i64,
    }

    impl FlagEvaluator for PanicsFirst {
        fn bool_value(&self, _: &str, _: &EvaluationContext, _: bool) -> Option<bool> {
            None
        }

        fn int_value(&self, _: &str, _: &EvaluationContext, _: i64) -> Option<i64> {
            use std::sync::atomic::Ordering;
            let remaining = self.remaining_panics.load(Ordering::SeqCst);
            if remaining > 0 {
                self.remaining_panics.store(remaining - 1, Ordering::SeqCst);
                panic!("injected evaluation panic");
            }
            Some(self.value)
        }

        fn str_value(&self, _: &str, _: &EvaluationContext, _: &str) -> Option<String> {
            None
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_refresh_does_not_stop_the_loop() {
        let flags = Arc::new(FeatureFlags::from_evaluator(
            "test",
            Arc::new(PanicsFirst {
                remaining_panics: 1.into(),
                value: 4,
            }),
        ));
        let gate = ConcurrencyGate::new(10);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run(
            flags,
            vec![ManagedGate::new(
                "history_reads",
                &crate::settings::HISTORY_READS_CAP,
                gate.clone(),
            )],
            cancel.clone(),
        ));

        // The first tick panics; the gate keeps its ceiling.
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(gate.limit(), 10, "a panicked refresh applies nothing");
        tokio::time::sleep(REFRESH_INTERVAL).await;
        assert_eq!(gate.limit(), 4, "the next tick applies the flag");

        cancel.cancel();
        task.await
            .expect("the loop survives the panic and stops on cancel");
    }
}
