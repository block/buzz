//! The `push.wake` handler for the generic outbox.
//!
//! [`worker`] runs a `buzz_outbox::Worker` over the items of kind
//! [`KIND`]. [`WakeHandler`] revalidates an item against the current lease and
//! source event, authorizes the reader, sends the wake to the gateway
//! (`super::deliver_wake`, the delivery the legacy table's worker also runs),
//! and returns the item's [`Outcome`]:
//!
//! - a suppressed or permanently failed wake, an expired one, or an item whose
//!   payload is not canonical (32-byte lowercase hex ids): [`Outcome::Fail`],
//!   nothing sent. The payload's deadline is checked before any read, so a
//!   read that keeps failing cannot keep an expired wake deferring;
//! - a gateway that asked for a retry: [`Outcome::Retry`] with a doubling
//!   backoff based on the delay the gateway gave, at most an hour; an
//!   unreachable or rate-limiting one: [`Outcome::Retry`] with a doubling
//!   backoff from 2 seconds. On attempt 8 (`super::MAX_ATTEMPTS`) either one
//!   is [`Outcome::Fail`] instead, as on the legacy queue;
//! - anything that stops the attempt before the gateway call (a failed
//!   database read, including the membership read and taking the community
//!   serving lease, or a missing gateway URL): [`Outcome::Defer`], nothing
//!   sent and no attempt spent, so such a failure can only let the wake
//!   expire. Only a fenced or missing community is a [`Outcome::Fail`];
//! - an archived community: [`Outcome::Defer`] until a restore or the wake's
//!   expiry, nothing sent;
//! - a serving lease lost while the gateway request ran: [`Outcome::Retry`]
//!   with the policy's backoff, an attempt that may have reached the gateway;
//! - an accepted wake, or a replay of one the gateway finished: [`Outcome::Done`].
//!
//! A deferral waits at least the worker's poll interval, 30 seconds until
//! writers queue wakes here. Items carry no claim limit of their own
//! (`buzz_db::push::WAKE_MAX_ATTEMPTS`), so a claim whose lease ended
//! without a finish never fails a wake by itself; the 8-attempt limit is read
//! only after a gateway error, as `docs/buzz-push.md` describes.
//!
//! Delivery is at least once. The gateway request id is the item id on every
//! attempt, so the gateway's replay fence stops a second send.

use std::sync::Arc;
use std::time::Duration;

use buzz_db::push::{WakePayload, WAKE_OUTBOX_KIND};
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use tracing::error;

use super::{
    deliver_wake, record_delivery, Disposition, WakeSource, MAX_ATTEMPTS, UNSENT_RETRY_DELAY,
};
use crate::state::AppState;

/// The generic outbox kind of push wakes.
pub const KIND: &str = WAKE_OUTBOX_KIND;

/// How a worker runs [`KIND`]: batches of 16 under a 30-second lease, so a
/// pod that dies mid-delivery hands its wakes to another pod when the lease
/// ends; done records kept for a day, so a rematched event still finds the
/// dedup key of a delivered wake, and failed records for a week.
pub fn policy() -> Policy {
    Policy {
        batch: 16,
        lease: Duration::from_secs(30),
        // No writer queues wakes here yet, so an idle pod checks rarely
        // instead of reading the shared pool every second. The change that
        // switches writers shortens this; items queued in the meantime still
        // drain, a poll later.
        poll_interval: Duration::from_secs(30),
        keep_done: true,
        done_retention: Duration::from_secs(24 * 60 * 60),
        failed_retention: Duration::from_secs(7 * 24 * 60 * 60),
        ..Policy::new(KIND)
    }
}

/// A worker over the generic outbox that delivers push wakes, or `None`
/// when the gateway HTTP client cannot be built.
pub fn worker(state: &Arc<AppState>) -> Option<Worker<buzz_outbox::OutboxStore, WakeHandler>> {
    let http = match buzz_core::http::client_builder()
        .timeout(state.config.push_gateway_timeout)
        .build()
    {
        Ok(http) => http,
        Err(error) => {
            error!(%error, "push HTTP client initialization failed");
            record_delivery("configuration_error");
            return None;
        }
    };
    let handler = WakeHandler {
        state: Arc::clone(state),
        http,
    };
    Some(Worker::new(state.db.outbox_store(), handler, policy()))
}

/// Delivers a claimed push wake.
pub struct WakeHandler {
    state: Arc<AppState>,
    http: reqwest::Client,
}

impl Handler for WakeHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        let payload = match WakePayload::from_item(item) {
            Ok(payload) => payload,
            // No retry can fix an item that does not say what to wake.
            Err(error) => {
                record_delivery("failed");
                return Outcome::Fail {
                    error: error.to_string(),
                };
            }
        };
        // The revalidation read checks the deadline too. Checking it first
        // also ends an expired wake while that read keeps failing.
        if payload.expires_at <= chrono::Utc::now().timestamp() {
            record_delivery("suppressed");
            return Outcome::Fail {
                error: "expired".to_owned(),
            };
        }
        let disposition = deliver_wake(
            &self.state,
            &self.http,
            &WakeSource::Item {
                item,
                payload: &payload,
            },
        )
        .await;
        let (outcome, label) = outcome_for(item, disposition);
        record_delivery(label);
        outcome
    }
}

/// The item's [`Outcome`] for `disposition`, and the delivery metric label.
fn outcome_for(item: &ClaimedItem, disposition: Disposition) -> (Outcome, &'static str) {
    match disposition {
        Disposition::Done(label) => (Outcome::Done, label),
        // The outbox finishes a claim only while its lease is live, so an
        // expired claim changes nothing and the item is claimed again.
        Disposition::Suppress => (
            Outcome::Fail {
                error: "suppressed".to_owned(),
            },
            "suppressed",
        ),
        Disposition::Fail(label) => (
            Outcome::Fail {
                error: label.to_owned(),
            },
            label,
        ),
        // The gateway answered with an error on the wake's last attempt.
        Disposition::Retry { reason, .. } if item.attempt >= MAX_ATTEMPTS => (
            Outcome::Fail {
                error: reason.to_owned(),
            },
            "exhausted",
        ),
        Disposition::Retry { delay, reason } => (
            Outcome::Retry {
                error: reason.to_owned(),
                after: Some(delay),
            },
            "retry",
        ),
        // Nothing was sent, so the attempt is not spent.
        Disposition::Unfinished { label } => (
            Outcome::Defer {
                after: UNSENT_RETRY_DELAY,
            },
            label,
        ),
        Disposition::Interrupted { error } => (Outcome::Retry { error, after: None }, "suppressed"),
        Disposition::Defer { delay } => (Outcome::Defer { after: delay }, "retry"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::CommunityId;
    use chrono::Utc;
    use uuid::Uuid;

    fn item(attempt: i32) -> ClaimedItem {
        ClaimedItem {
            community: CommunityId::from_uuid(Uuid::new_v4()),
            channel_id: None,
            id: Uuid::new_v4(),
            kind: KIND.to_owned(),
            payload: serde_json::json!({}),
            attempt,
            max_attempts: buzz_db::push::WAKE_MAX_ATTEMPTS,
            created_at: Utc::now(),
            claim_id: Uuid::new_v4(),
        }
    }

    #[test]
    fn policy_matches_the_wake_settings() {
        let policy = policy().normalized();
        assert_eq!(policy.kind, "push.wake");
        assert_eq!(policy.lease, Duration::from_secs(30));
        assert!(policy.keep_done);
        assert_eq!(policy.done_retention, Duration::from_secs(24 * 3600));
        assert_eq!(policy.failed_retention, Duration::from_secs(7 * 24 * 3600));
        // The claim never fails a wake by count; the handler stops gateway
        // errors at 8.
        assert_eq!(buzz_db::push::WAKE_MAX_ATTEMPTS, i32::MAX);
        assert_eq!(MAX_ATTEMPTS, 8);
    }

    #[test]
    fn done_dispositions_end_the_item() {
        for label in ["accepted", "replay_terminal"] {
            let (outcome, recorded) = outcome_for(&item(1), Disposition::Done(label));
            assert_eq!(outcome, Outcome::Done);
            assert_eq!(recorded, label);
        }
    }

    #[test]
    fn suppressed_and_rejected_wakes_fail_the_item() {
        let (outcome, recorded) = outcome_for(&item(1), Disposition::Suppress);
        assert_eq!(
            outcome,
            Outcome::Fail {
                error: "suppressed".to_owned()
            }
        );
        assert_eq!(recorded, "suppressed");
        for label in ["invalid_endpoint", "failed"] {
            let (outcome, recorded) = outcome_for(&item(1), Disposition::Fail(label));
            assert_eq!(
                outcome,
                Outcome::Fail {
                    error: label.to_owned()
                }
            );
            assert_eq!(recorded, label);
        }
    }

    /// Mutation: leave the 8-attempt limit to the outbox claim, or apply it
    /// below attempt 8 -> RED.
    #[test]
    fn a_gateway_retry_carries_its_delay_and_fails_on_attempt_8() {
        let retry = |delay| Disposition::Retry {
            delay,
            reason: "gateway unavailable",
        };
        for attempt in [2, 7] {
            let (outcome, label) = outcome_for(&item(attempt), retry(Duration::from_secs(14)));
            assert_eq!(
                outcome,
                Outcome::Retry {
                    error: "gateway unavailable".into(),
                    after: Some(Duration::from_secs(14)),
                },
                "{attempt}"
            );
            assert_eq!(label, "retry");
        }
        for attempt in [8, 9] {
            let (outcome, label) = outcome_for(&item(attempt), retry(Duration::from_secs(14)));
            assert_eq!(
                outcome,
                Outcome::Fail {
                    error: "gateway unavailable".into()
                },
                "{attempt}"
            );
            assert_eq!(label, "exhausted");
        }
    }

    /// Mutation: retry an attempt that stopped before the send, so a database
    /// error can fail a wake on attempt 8 without a gateway call -> RED.
    #[test]
    fn an_attempt_stopped_before_the_send_defers_without_spending_it() {
        for attempt in [1, 8] {
            let (outcome, label) = outcome_for(
                &item(attempt),
                Disposition::Unfinished {
                    label: "worker_error",
                },
            );
            assert_eq!(
                outcome,
                Outcome::Defer {
                    after: Duration::from_secs(2)
                },
                "{attempt}"
            );
            assert_eq!(label, "worker_error");
        }
    }

    /// Mutation: defer a wake whose gateway request may have been sent -> RED.
    #[test]
    fn a_lease_lost_during_the_send_retries_as_an_attempt() {
        let (outcome, label) = outcome_for(
            &item(1),
            Disposition::Interrupted {
                error: "lost".into(),
            },
        );
        assert_eq!(
            outcome,
            Outcome::Retry {
                error: "lost".into(),
                after: None
            }
        );
        assert_eq!(label, "suppressed");
    }

    /// Mutation: suppress or retry an archived community's wake -> RED.
    #[test]
    fn an_archived_community_defers_its_wake() {
        let disposition = super::super::archived_wake();
        assert!(
            matches!(disposition, Disposition::Defer { delay } if delay == Duration::from_secs(60)),
            "an archived community defers its wakes for a minute"
        );
        let (outcome, _) = outcome_for(&item(8), disposition);
        assert_eq!(
            outcome,
            Outcome::Defer {
                after: Duration::from_secs(60)
            }
        );
    }

    #[test]
    fn retry_delay_doubles_per_attempt_and_is_bounded() {
        assert_eq!(super::super::retry_delay(1, 2), Duration::from_secs(2));
        assert_eq!(super::super::retry_delay(3, 2), Duration::from_secs(8));
        assert_eq!(super::super::retry_delay(8, 2), Duration::from_secs(128));
        assert_eq!(
            super::super::retry_delay(1, i64::MAX),
            Duration::from_secs(3600)
        );
        assert_eq!(super::super::retry_delay(1, -5), Duration::ZERO);
    }

    /// Mutation: honor an explicit gateway delay flat instead of using it as
    /// the backoff base -> RED.
    #[test]
    fn an_explicit_gateway_delay_backs_off_like_main_and_is_capped() {
        let delay = super::super::gateway_retry_delay;
        // A repeated 60 s hint doubles per attempt, as main's legacy queue
        // does, so 8 attempts outlast the first 7 minutes.
        assert_eq!(delay(1, Some(60)), Duration::from_secs(60));
        assert_eq!(delay(3, Some(60)), Duration::from_secs(240));
        assert_eq!(delay(5, Some(60)), Duration::from_secs(960));
        assert_eq!(delay(7, Some(60)), Duration::from_secs(3600));
        assert_eq!(delay(1, Some(3601)), Duration::from_secs(3600));
        assert_eq!(delay(3, Some(i64::MAX)), Duration::from_secs(3600));
        // A gateway that names no delay gets the 2 s base.
        for none in [None, Some(0), Some(-4)] {
            assert_eq!(delay(3, none), Duration::from_secs(8));
        }
    }

    /// Mutation: return `Disposition::Retry` or `Disposition::Unfinished` for
    /// a failed membership read, so the queue fails the wake on its last
    /// attempt before any gateway call -> RED.
    #[test]
    fn a_failed_membership_read_defers_without_spending_an_attempt() {
        let id = uuid::Uuid::new_v4();
        let disposition = super::super::membership_read_failure(&id, &"statement timeout");
        assert!(
            matches!(disposition, Disposition::Defer { delay } if delay == Duration::from_secs(2)),
            "a failed membership read defers for 2 seconds"
        );
        // On its last attempt too, the outbox keeps the item.
        let (outcome, label) = outcome_for(&item(8), disposition);
        assert!(
            matches!(outcome, Outcome::Defer { after } if after == Duration::from_secs(2)),
            "{outcome:?}"
        );
        assert_eq!(label, "retry");
    }

    /// Mutation: treat every acquisition error as a fence -> RED.
    #[test]
    fn only_a_denied_serving_lease_suppresses_the_wake() {
        let id = uuid::Uuid::new_v4();
        let denied = anyhow::Error::new(buzz_db::DbError::AccessDenied("fenced".into()));
        assert!(matches!(
            super::super::serving_lease_failure(&id, &denied),
            Disposition::Suppress
        ));
        let timeout = anyhow::Error::new(buzz_db::DbError::from(sqlx::Error::Io(
            std::io::Error::new(std::io::ErrorKind::TimedOut, "deadline"),
        )));
        let Disposition::Unfinished { label } = super::super::serving_lease_failure(&id, &timeout)
        else {
            panic!("a timeout is retried, not suppressed");
        };
        assert_eq!(label, "worker_error");
        let other = anyhow::anyhow!("connection reset");
        assert!(matches!(
            super::super::serving_lease_failure(&id, &other),
            Disposition::Unfinished { .. }
        ));
    }
}
