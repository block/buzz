//! The read-state signal: after a write commits, the relay tells the person's
//! own open connections that their read state changed, so an open device
//! makes its `since` read now instead of on its next foreground.
//!
//! The signal is an ephemeral, relay-signed event of
//! [`KIND_READ_STATE_CHANGED`] with one `p` tag naming the person. It carries
//! no ids. The P-gate lets only that person subscribe to it, and ingest
//! refuses it from clients.

use crate::state::AppState;
use buzz_core::{kind::KIND_READ_STATE_CHANGED, StoredEvent, TenantContext};
use dashmap::mapref::entry::Entry;
use nostr::{EventBuilder, Kind, PublicKey, Tag};
use std::{sync::Arc, time::Duration};

/// How long a signal waits for more writes of the same person to cover.
const COALESCE: Duration = Duration::from_millis(250);

/// Tell `actor`'s connections, on every relay node, that their read state
/// changed. Best effort: a device that misses it reads on its next foreground.
/// It runs off the request, so a slow Redis never delays the response.
///
/// Writes of one person within [`COALESCE`] share a signal, sent after the
/// last of them committed. Returns the signal's content when it covers only
/// this write so far. A write that joins one gives it new content and returns
/// `None`, so no device takes a signal that also covers another device's
/// write for its own.
///
/// It sends nothing until the operator turns the signal on: the event reaches
/// every node, and a node without the reader checks must not see one.
pub(super) fn spawn(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    actor: PublicKey,
) -> Option<String> {
    if !state.config.buzz_v1_read_state_signal_enabled {
        return None;
    }
    // Random, so two signals in one second stay distinct: an identical event
    // would be dropped as a duplicate, and the later write missed.
    let nonce = hex::encode(rand::random::<[u8; 16]>());
    let key = (tenant.community(), actor);
    match state.read_state_signals_pending.entry(key) {
        Entry::Occupied(mut pending) => {
            pending.insert(nonce);
            metrics::counter!("buzz_read_state_signals_total", "outcome" => "coalesced")
                .increment(1);
            return None;
        }
        Entry::Vacant(slot) => slot.insert(nonce.clone()),
    };
    let (state, tenant) = (Arc::clone(state), tenant.clone());
    let tracker = state.read_state_signal_tasks.clone();
    tracker.spawn(async move {
        tokio::time::sleep(COALESCE).await;
        // Taken before the send, so a write from here on starts its own.
        if let Some((_, nonce)) = state.read_state_signals_pending.remove(&key) {
            send(&state, &tenant, &actor, nonce).await;
        }
    });
    Some(nonce)
}

async fn send(state: &AppState, tenant: &TenantContext, actor: &PublicKey, nonce: String) {
    let event = match EventBuilder::new(Kind::Custom(KIND_READ_STATE_CHANGED as u16), nonce)
        .tag(Tag::public_key(*actor))
        .sign_with_keys(&state.relay_keypair)
    {
        Ok(event) => event,
        Err(e) => {
            tracing::warn!("read-state signal not signed: {e}");
            return;
        }
    };
    let stored = StoredEvent::new(event, None);
    let published = crate::handlers::event::deliver_relay_event(state, tenant, &stored).await;
    let outcome = if published { "sent" } else { "failed" };
    metrics::counter!("buzz_read_state_signals_total", "outcome" => outcome).increment(1);
}
