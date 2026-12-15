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
use nostr::{EventBuilder, Kind, PublicKey, Tag};
use std::sync::Arc;

/// Tell `actor`'s connections, on every relay node, that their read state
/// changed. Best effort: a device that misses it reads on its next foreground.
/// It runs off the request, so a slow Redis never delays the response.
///
/// It sends nothing until the operator turns the signal on: the event reaches
/// every node, and a node without the reader checks must not see one.
pub(super) fn spawn(state: &Arc<AppState>, tenant: &TenantContext, actor: PublicKey) {
    if !state.config.buzz_v1_read_state_signal_enabled {
        return;
    }
    let (state, tenant) = (Arc::clone(state), tenant.clone());
    let tracker = state.read_state_signal_tasks.clone();
    tracker.spawn(async move { send(&state, &tenant, &actor).await });
}

async fn send(state: &AppState, tenant: &TenantContext, actor: &PublicKey) {
    // A random nonce keeps two signals in one second distinct: an identical
    // event would be dropped as a duplicate, and the later write missed.
    let nonce = hex::encode(rand::random::<[u8; 16]>());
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
    crate::handlers::event::deliver_relay_event(state, tenant, &StoredEvent::new(event, None))
        .await;
}
