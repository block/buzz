//! How a rejected client frame is addressed back to the client.
//!
//! NIP-01 gives every request type its own acknowledgement channel, and a
//! rejection is only actionable if it travels on the same one: a REQ or COUNT
//! refusal settles on `CLOSED`, an EVENT on `OK`. Rejecting an EVENT with a bare
//! `NOTICE` leaves a client that tracks pending publishes by event id with
//! nothing to key on, so the send cannot fail — it can only time out.

use crate::admission::AdmissionError;
use crate::connection::{AuthState, ConnectionState};
use crate::protocol::{ClientMessage, RelayMessage};
use crate::settings;
use crate::state::AppState;
use buzz_auth::LimitType;

/// What a rejected client frame is correlated back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RejectionTarget<'a> {
    /// A REQ or COUNT names the query it opened.
    Subscription(&'a str),
    /// An EVENT names the event it submitted.
    Event(nostr::EventId),
    /// No per-request correlation exists — connection-scoped notice.
    Connection,
}

/// Picks the acknowledgement channel a rejection of `msg` must travel on.
pub(crate) fn rejection_target_for(msg: &ClientMessage) -> RejectionTarget<'_> {
    match msg {
        ClientMessage::Req { sub_id, .. }
        | ClientMessage::Count { sub_id, .. }
        | ClientMessage::ArtifactSync { sub_id, .. } => {
            RejectionTarget::Subscription(sub_id.as_str())
        }
        ClientMessage::Event(event) => RejectionTarget::Event(event.id),
        _ => RejectionTarget::Connection,
    }
}

/// Renders `reason` as the rejection frame `target`'s acknowledgement channel
/// expects.
pub(crate) fn request_rejection_message(target: RejectionTarget<'_>, reason: &str) -> String {
    match target {
        RejectionTarget::Subscription(sub_id) => RelayMessage::closed(sub_id, reason),
        RejectionTarget::Event(event_id) => RelayMessage::ok(&event_id.to_hex(), false, reason),
        RejectionTarget::Connection => RelayMessage::notice(reason),
    }
}

/// Applies the WebSocket admission quotas to `msg`. A rejection is addressed
/// to the frame's own acknowledgement channel, and its fixed access-log reason
/// is returned.
pub(crate) async fn enforce_ws_admission(
    msg: &ClientMessage,
    conn: &ConnectionState,
    state: &AppState,
) -> Result<(), &'static str> {
    let is_event = matches!(msg, ClientMessage::Event(_));
    if !is_event
        && !matches!(
            msg,
            ClientMessage::Req { .. }
                | ClientMessage::Count { .. }
                | ClientMessage::ArtifactSync { .. }
        )
    {
        return Ok(());
    }

    let (pubkey, is_agent) = {
        match conn.auth_state_snapshot() {
            AuthState::Authenticated(ctx) => (ctx.pubkey, ctx.agent_owner_pubkey.is_some()),
            _ => return Ok(()),
        }
    };

    enforce_live_grant(msg, conn, state).await?;

    let flags = &state.feature_flags;
    let community = conn.tenant.community();
    let (ws_window_secs, ws_limit) = crate::admission::ws_admission_budget(
        flags.for_community(&settings::HUMAN_WS_EVENTS_PER_SEC, community),
    );
    let ws_result = crate::admission::check_principal(
        state.admission_rate_limiter.as_ref(),
        &conn.tenant,
        &pubkey,
        LimitType::WsEvents,
        ws_window_secs,
        ws_limit,
    )
    .await;
    send_admission_result(conn, state, ws_result, msg, "ws_operations").await?;

    if matches!(msg, ClientMessage::Event(event) if !buzz_core::kind::is_ephemeral(event.kind.as_u16() as u32))
    {
        let message_limit = if is_agent {
            crate::admission::agent_tier::agent_messages_per_min(state, community, &pubkey).await
        } else {
            Ok(flags.for_community(&settings::HUMAN_MESSAGES_PER_MIN, community))
        };
        let message_result = match message_limit {
            Ok(limit) => {
                crate::admission::check_principal(
                    state.admission_rate_limiter.as_ref(),
                    &conn.tenant,
                    &pubkey,
                    LimitType::Messages,
                    60,
                    limit,
                )
                .await
            }
            Err(error) => Err(error),
        };
        // Only persistable EVENT attempts consume the minute quota. Ephemeral activity
        // still passes the shared WS flood limit above and normal event auth.
        send_admission_result(conn, state, message_result, msg, "messages").await?;
    }

    Ok(())
}

/// Refuses `msg` unless the virtual grant this socket was admitted under is
/// still current in shared storage, so a revocation committed on any pod
/// stops the next REQ/EVENT without waiting for its notification. A revoked
/// socket then closes through the NIP-FI denial transition; a failed read
/// refuses the frame and keeps the socket. JWT sessions are not read.
async fn enforce_live_grant(
    msg: &ClientMessage,
    conn: &ConnectionState,
    state: &AppState,
) -> Result<(), &'static str> {
    let (reason, revoked) =
        match crate::nip_fi_virtual_trust::live_grant_current(state, conn.conn_id).await {
            Ok(true) => return Ok(()),
            Ok(false) => ("restricted: authorization denied", true),
            Err(error) => {
                tracing::warn!(%error, "nip-fi virtual grant read failed");
                ("restricted: authorization unavailable", false)
            }
        };
    match msg {
        ClientMessage::Req { sub_id, .. } | ClientMessage::ArtifactSync { sub_id, .. } => {
            crate::handlers::close::refuse(sub_id, reason, conn, state).await;
        }
        _ => {
            conn.send(request_rejection_message(rejection_target_for(msg), reason));
        }
    }
    if revoked {
        conn.community_control
            .manager_disconnect_nip_fi(&conn.terminal_ctrl_tx);
    }
    Err("nip_fi_grant")
}

/// Forwards an admission verdict to the client, returning the access-log
/// reason when the frame was refused.
///
/// The rejection target is derived from `msg` here rather than supplied by the
/// caller: every quota check in this module must address its rejection to the
/// rejected frame's own acknowledgement channel, so there is deliberately no way
/// for a call site to name a different one.
async fn send_admission_result(
    conn: &ConnectionState,
    state: &AppState,
    result: Result<(), AdmissionError>,
    msg: &ClientMessage,
    bucket: &'static str,
) -> Result<(), &'static str> {
    let (reason, label, logged) = match result {
        Ok(()) => return Ok(()),
        Err(AdmissionError::Exceeded { reset_in_secs }) => (
            format!("rate-limited: quota exceeded; retry in {reset_in_secs}s"),
            "quota",
            "quota_exceeded",
        ),
        Err(AdmissionError::Unavailable) => (
            "rate-limited: shared admission unavailable".to_owned(),
            "unavailable",
            "admission_unavailable",
        ),
    };
    metrics::counter!("buzz_admission_rejections_total", "transport" => "websocket", "reason" => label, "bucket" => bucket).increment(1);
    match msg {
        // A refused REQ or sync retires whatever held its ID before `CLOSED`.
        ClientMessage::Req { sub_id, .. } | ClientMessage::ArtifactSync { sub_id, .. } => {
            crate::handlers::close::refuse(sub_id, &reason, conn, state).await;
        }
        _ => {
            let queued = conn.send(request_rejection_message(
                rejection_target_for(msg),
                &reason,
            ));
            if let ClientMessage::Event(event) = msg {
                crate::access::WriteLog::refused(conn, event, logged, queued);
            }
        }
    }
    Err(logged)
}

#[cfg(test)]
mod tests {
    //! A rejected frame must be answerable on the acknowledgement channel the
    //! client is actually waiting on.
    //!
    //! History: an over-quota EVENT used to be rejected with a bare
    //! `["NOTICE", reason]`. A NOTICE carries no event id, and desktop/mobile
    //! settle pending publishes only from an `OK` keyed by event id, so the
    //! rejection was unaddressable: the send could not fail, it could only time
    //! out (25s in Desktop, `PUBLISH_TIMEOUT_MS`) and surface as a message stuck
    //! on "Sending…". Startup quota exhaustion made it routine in the first
    //! seconds after launch.
    //!
    //! These tests drive the production rejection path — a real parsed
    //! `ClientMessage` through `enforce_ws_admission` and
    //! `send_admission_result` — and assert on the frame that reaches the
    //! connection's outbound channel.

    use std::sync::Arc;

    use axum::extract::ws::Message as WsMessage;
    use nostr::{EventBuilder, Keys, Kind};
    use tokio::sync::mpsc;

    use crate::connection::tests::{authenticated_state, read_frame, test_conn_with_auth};
    use crate::connection::AuthState;

    use super::*;

    fn sent_frame(rx: &mut mpsc::Receiver<WsMessage>) -> serde_json::Value {
        read_frame(rx)
    }

    fn test_conn() -> (Arc<ConnectionState>, mpsc::Receiver<WsMessage>) {
        test_conn_with_auth(AuthState::Failed)
    }

    /// Parses a real EVENT frame exactly as the recv loop does, so the test is
    /// coupled to production parsing and not to a hand-built target.
    fn parsed_event_message() -> (ClientMessage, String) {
        let event = EventBuilder::new(Kind::TextNote, "hello")
            .sign_with_keys(&Keys::generate())
            .expect("sign event");
        let event_id = event.id.to_hex();
        let frame = serde_json::json!(["EVENT", event]).to_string();
        (ClientMessage::parse(&frame).expect("parse EVENT"), event_id)
    }

    /// The regression: an over-quota EVENT must be rejected with
    /// `OK(event_id, false, reason)` so the client can settle the exact pending
    /// publish it belongs to. A NOTICE here reintroduces the 25s send stall.
    #[tokio::test]
    async fn over_quota_event_is_rejected_with_a_correlated_ok() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut rx) = test_conn();
        let (msg, event_id) = parsed_event_message();

        let admitted = send_admission_result(
            &conn,
            &state,
            Err(AdmissionError::Exceeded { reset_in_secs: 7 }),
            &msg,
            "ws_operations",
        )
        .await;

        assert!(admitted.is_err(), "an over-quota frame is not admitted");
        let frame = sent_frame(&mut rx);
        assert_eq!(
            frame[0], "OK",
            "an EVENT rejection must travel on the OK channel — a NOTICE cannot \
             be correlated to a pending publish, so the send hangs until the \
             client's publish timeout instead of failing"
        );
        assert_eq!(
            frame[1], event_id,
            "the OK must name the rejected event id, which is what the client's \
             pending-publish map is keyed by"
        );
        assert_eq!(frame[2], false, "and must be an explicit rejection");
        assert_eq!(
            frame[3], "rate-limited: quota exceeded; retry in 7s",
            "the retry hint must survive so the client can arm its gate"
        );
    }

    /// The same correlation is required when admission is unavailable rather
    /// than exceeded — both branches strand a send if they emit a NOTICE.
    #[tokio::test]
    async fn event_rejected_for_unavailable_admission_is_also_correlated() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut rx) = test_conn();
        let (msg, event_id) = parsed_event_message();

        let _ = send_admission_result(
            &conn,
            &state,
            Err(AdmissionError::Unavailable),
            &msg,
            "ws_operations",
        )
        .await;

        let frame = sent_frame(&mut rx);
        assert_eq!(frame[0], "OK");
        assert_eq!(frame[1], event_id);
        assert_eq!(frame[2], false);
    }

    /// The write line's `ok_queued` for an over-quota EVENT, with the outbound
    /// channel `open`, full or closed: absent when the OK was queued, `false`
    /// when it was not. Mutation: pass `true` instead of the send result at
    /// the refusal site → RED.
    #[tokio::test]
    async fn admission_write_line_records_whether_its_ok_was_queued() {
        let state = crate::state::tests::test_state().await;
        let mut got = Vec::new();
        for channel in ["open", "full", "closed"] {
            let (conn, rx) = test_conn();
            let _rx = match channel {
                "full" => {
                    while conn.send(String::new()) {}
                    Some(rx)
                }
                "closed" => {
                    drop(rx);
                    None
                }
                _ => Some(rx),
            };
            let (msg, _) = parsed_event_message();
            let (guard, out) = crate::access::tests::capture_access_only(tracing::Level::INFO);
            let _ = send_admission_result(
                &conn,
                &state,
                Err(AdmissionError::Unavailable),
                &msg,
                "ws_operations",
            )
            .await;
            drop(guard);
            let line = out
                .lines()
                .into_iter()
                .find(|l| l["event"] == "write")
                .expect("write line");
            got.push(format!(
                "{channel}:{}/{}",
                line["outcome"], line["ok_queued"]
            ));
        }
        assert_eq!(
            got,
            [
                r#"open:"rejected"/null"#,
                r#"full:"rejected"/false"#,
                r#"closed:"rejected"/false"#
            ]
        );
    }

    #[tokio::test]
    async fn unavailable_virtual_grant_retires_the_replaced_request() {
        let state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://u@127.0.0.1:1/x",
        )
        .await;
        let (conn, mut rx) = test_conn();
        state.conn_manager.register(
            conn.conn_id,
            conn.send_tx.clone(),
            conn.ctrl_tx.clone(),
            conn.terminal_ctrl_tx.clone(),
            None,
            conn.cancel.clone(),
            conn.tenant.community(),
            conn.backpressure_count.clone(),
            conn.subscriptions.clone(),
            3,
            conn.community_control.clone(),
        );
        let session = crate::nip_fi_core::NipFiSession::virtual_for_test(
            "urn:buzz:nip-fi:allowlist:https://a.example.org",
            None,
            7,
        );
        state
            .conn_manager
            .set_authenticated_identity(conn.conn_id, vec![2; 32], Some(session));
        crate::handlers::close::admit("old", &conn).await.unwrap();
        let msg = ClientMessage::parse(r#"["REQ","old",{"kinds":[1]}]"#).unwrap();
        assert_eq!(
            enforce_live_grant(&msg, &conn, &state).await,
            Err("nip_fi_grant")
        );
        assert_eq!(
            sent_frame(&mut rx),
            serde_json::json!(["CLOSED", "old", "restricted: authorization unavailable"])
        );
        assert!(!conn.subscriptions.lock().await.contains_key("old"));
        assert!(!conn.cancel.is_cancelled());
    }

    /// A REQ still settles on CLOSED, which carries the subscription id. This
    /// pins the pre-existing behavior the fix must not disturb.
    #[tokio::test]
    async fn over_quota_req_still_closes_the_subscription() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut rx) = test_conn();
        let raw = serde_json::json!(["REQ", "history-abc", {"kinds": [1]}]).to_string();
        let msg = ClientMessage::parse(&raw).expect("parse REQ");

        let _ = send_admission_result(
            &conn,
            &state,
            Err(AdmissionError::Exceeded { reset_in_secs: 7 }),
            &msg,
            "ws_operations",
        )
        .await;

        let frame = sent_frame(&mut rx);
        assert_eq!(frame[0], "CLOSED");
        assert_eq!(
            frame[1], "history-abc",
            "a REQ rejection must name the subscription it rejected"
        );
        assert_eq!(frame[2], "rate-limited: quota exceeded; retry in 7s");
    }

    /// NIP-45 uses `CLOSED(query_id, reason)` when a relay refuses a COUNT.
    #[tokio::test]
    async fn over_quota_count_closes_the_query() {
        let state = crate::state::tests::test_state().await;
        let (conn, mut rx) = test_conn();
        let raw = serde_json::json!(["COUNT", "count-abc", {"kinds": [1]}]).to_string();
        let msg = ClientMessage::parse(&raw).expect("parse COUNT");

        let _ = send_admission_result(
            &conn,
            &state,
            Err(AdmissionError::Exceeded { reset_in_secs: 7 }),
            &msg,
            "ws_operations",
        )
        .await;

        let frame = sent_frame(&mut rx);
        assert_eq!(frame[0], "CLOSED");
        assert_eq!(frame[1], "count-abc");
        assert_eq!(frame[2], "rate-limited: quota exceeded; retry in 7s");
    }

    /// Drives the real entry point `handle_text_message` calls, so the wiring
    /// between `enforce_ws_admission` and the target choice is under test and
    /// not just the leaf renderer.
    ///
    /// The state's Redis is deliberately unreachable, which makes admission
    /// return `Unavailable` — a production rejection path that needs no live
    /// quota burst to reach.
    async fn enforce_against_unreachable_admission(raw: &str) -> serde_json::Value {
        let state = crate::state::tests::test_state().await;
        let (conn, mut rx) = test_conn_with_auth(authenticated_state());
        let msg = ClientMessage::parse(raw).expect("parse client frame");

        let admitted = enforce_ws_admission(&msg, &conn, &state).await.is_ok();
        assert!(!admitted, "an unadmitted frame must not be handled");
        sent_frame(&mut rx)
    }

    #[tokio::test]
    async fn enforce_ws_admission_rejects_an_event_on_the_ok_channel() {
        let event = EventBuilder::new(Kind::TextNote, "hello")
            .sign_with_keys(&Keys::generate())
            .expect("sign event");
        let event_id = event.id.to_hex();
        let raw = serde_json::json!(["EVENT", event]).to_string();

        let frame = enforce_against_unreachable_admission(&raw).await;

        assert_eq!(
            frame[0], "OK",
            "the admission gate must reject an EVENT on the channel the client's \
             pending publish is keyed by, or the send can only time out"
        );
        assert_eq!(frame[1], event_id);
        assert_eq!(frame[2], false);
    }

    #[tokio::test]
    async fn enforce_ws_admission_rejects_a_count_on_the_closed_channel() {
        let raw = serde_json::json!(["COUNT", "count-abc", {"kinds": [1]}]).to_string();

        let frame = enforce_against_unreachable_admission(&raw).await;

        assert_eq!(frame[0], "CLOSED");
        assert_eq!(frame[1], "count-abc");
    }

    #[tokio::test]
    async fn enforce_ws_admission_rejects_a_req_on_the_closed_channel() {
        let raw = serde_json::json!(["REQ", "history-abc", {"kinds": [1]}]).to_string();

        let frame = enforce_against_unreachable_admission(&raw).await;

        assert_eq!(frame[0], "CLOSED");
        assert_eq!(frame[1], "history-abc");
    }
}

#[cfg(test)]
mod quota_tests;
