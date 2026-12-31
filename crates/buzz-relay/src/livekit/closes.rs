//! NIP-FI closes for huddle seats. A disconnect closes sessions even when its
//! deny is already past, so no later authority read can stand in for it.
use super::config::MAX_LEASE;
use buzz_auth::DenyScope;
use chrono::{DateTime, Utc};
use std::sync::{Mutex, PoisonError};

struct Close {
    issuer: String,
    pubkey: Vec<u8>,
    scope: DenyScope,
    at: DateTime<Utc>,
}

impl Close {
    /// A covered seat cannot renew, so it outlives its close by no lease.
    fn live(&self) -> bool {
        Utc::now().signed_duration_since(self.at) < MAX_LEASE
    }
}

/// The closes of the last lease. Each ends the seats admitted before it, even
/// one whose client is reconnecting, and none admitted later.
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
            close.live()
                && close.issuer == issuer
                && close.pubkey == pubkey
                && close.scope.covers(issued)
                && admitted.is_none_or(|admitted| admitted <= close.at)
        })
    }
}
