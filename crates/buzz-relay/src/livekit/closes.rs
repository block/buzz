//! NIP-FI closes for huddle seats. A disconnect closes sessions even when its
//! deny is already past, so no later authority read can stand in for it.
use super::config::MAX_LEASE;
use buzz_auth::DenyScope;
use chrono::{DateTime, TimeDelta, Utc};
use std::sync::{Mutex, PoisonError};

/// How far the clocks of two relay pods may differ. The pod that judges a seat
/// may not be the one that stamped it, so a close reaches this much later.
const CLOCK_SKEW: TimeDelta = TimeDelta::seconds(5);

struct Close {
    issuer: String,
    pubkey: Vec<u8>,
    scope: DenyScope,
    at: DateTime<Utc>,
}

impl Close {
    /// A covered seat cannot renew, so it ends within one lease. The second
    /// covers a lease that starts late in its request, and [`CLOCK_SKEW`].
    fn live(&self) -> bool {
        Utc::now().signed_duration_since(self.at) < MAX_LEASE * 2
    }
}

/// The closes of the last two leases. Each ends the seats admitted before it,
/// even one whose client is reconnecting, and none admitted over
/// [`CLOCK_SKEW`] later.
#[derive(Default)]
pub struct Closes(Mutex<Vec<Close>>);

impl Closes {
    pub(super) fn add(&self, issuer: &str, pubkey: &[u8], scope: DenyScope) {
        let mut closes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        closes.retain(Close::live);
        closes.push(Close {
            issuer: issuer.to_owned(),
            pubkey: pubkey.to_vec(),
            scope,
            at: Utc::now(),
        });
    }

    /// Whether a close ended the seat `issuer` admitted for `pubkey`, on an
    /// assertion issued at `issued`. An unknown admission time counts as old.
    pub(crate) fn covers(
        &self,
        issuer: &str,
        pubkey: &[u8],
        issued: DateTime<Utc>,
        admitted: Option<DateTime<Utc>>,
    ) -> bool {
        let closes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        closes.iter().any(|close| {
            close.pubkey == pubkey
                && close.issuer == issuer
                && close.scope.covers(issued)
                && admitted.is_none_or(|admitted| admitted <= close.at + CLOCK_SKEW)
                && close.live()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covered(age: TimeDelta, admitted_after: TimeDelta) -> bool {
        let at = Utc::now() - age;
        let closes = Closes::default();
        closes.0.lock().unwrap().push(Close {
            issuer: "issuer".into(),
            pubkey: vec![1; 32],
            scope: DenyScope::from_revoke_through(None),
            at,
        });
        closes.covers("issuer", &[1; 32], at, Some(at + admitted_after))
    }

    /// A grant minted by a slow request can still renew when its close is a
    /// full lease old.
    #[test]
    fn a_close_outlasts_every_lease_it_covers() {
        assert!(covered(
            MAX_LEASE + TimeDelta::seconds(4),
            TimeDelta::zero()
        ));
        assert!(!covered(MAX_LEASE * 2, TimeDelta::zero()));
    }

    /// A seat stamped by a pod whose clock runs ahead looks newer than the
    /// close here, and this pod may be the only one left to refuse it.
    #[test]
    fn a_close_covers_a_seat_stamped_by_a_faster_pod() {
        assert!(covered(TimeDelta::zero(), CLOCK_SKEW));
        let later = CLOCK_SKEW + TimeDelta::milliseconds(1);
        assert!(!covered(TimeDelta::zero(), later));
    }
}
