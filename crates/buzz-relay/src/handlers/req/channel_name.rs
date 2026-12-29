//! Authenticated, history-only lookup. The signed metadata can lag a channel
//! write, so only an explicit negative result is authoritative.

use buzz_core::channel_lookup::{parse, AMBIGUOUS, NOT_FOUND};
use nostr::Filter;
use uuid::Uuid;

use super::{claim_admitted_one_shot, history_read_closed_reason, unless_cancelled};
use crate::access::ReadLog;
use crate::connection::ConnectionState;
use crate::handlers::close::{close_if_owner, send_if_owner};
use crate::protocol::RelayMessage;
use crate::state::AppState;

pub(super) async fn handle(
    sub: &str,
    owner: u64,
    filters: &[Filter],
    allowed: Option<&[Uuid]>,
    conn: &ConnectionState,
    state: &AppState,
    access: &mut ReadLog,
) {
    let author = state.relay_keypair.public_key();
    let Some((name, confirm)) = parse(filters, author) else {
        access.deny("invalid_channel_name_query");
        close_if_owner(sub, owner, Some("invalid: channel name query"), conn, state).await;
        return;
    };
    let Ok(_permit) = conn.nip_fi_gate.acquire_effect().await else {
        access.deny("session_expired");
        close_if_owner(
            sub,
            owner,
            Some("restricted: authorization denied"),
            conn,
            state,
        )
        .await;
        return;
    };
    if claim_admitted_one_shot(sub, owner, conn, state)
        .await
        .is_none()
    {
        return;
    }
    let read = async {
        let events = match state
            .db
            .listed_channel_metadata(
                buzz_db::Scope::Community(conn.tenant.community()),
                name,
                &author.to_bytes(),
                allowed,
            )
            .await
        {
            Ok(events) => events,
            Err(error) => {
                access.db_failed(&error);
                return Some(history_read_closed_reason(&error, false));
            }
        };
        let event = match events.as_slice() {
            [] => {
                access.served();
                return Some(NOT_FOUND);
            }
            [event] => event,
            [a, b] if a.channel_id == b.channel_id => {
                access.error("duplicate_channel_metadata");
                return Some(super::DATABASE_ERROR_CLOSED);
            }
            _ => {
                access.error("ambiguous_channel_name");
                return Some(AMBIGUOUS);
            }
        };
        // The database's lower() may also fold non-ASCII characters.
        if confirm.is_some_and(|id| Some(id) != event.channel_id)
            || buzz_core::channel_lookup::listed_channel_id(&event.event, name) != event.channel_id
        {
            access.served();
            return Some(NOT_FOUND);
        }
        if send_if_owner(sub, owner, RelayMessage::event(sub, &event.event), conn).await {
            access.queued_one();
            if send_if_owner(sub, owner, RelayMessage::eose(sub), conn).await {
                access.served();
            }
        }
        None
    };
    let reason = unless_cancelled(conn, read).await.flatten();
    close_if_owner(sub, owner, reason, conn, state).await;
}

#[cfg(test)]
mod postgres_tests;
