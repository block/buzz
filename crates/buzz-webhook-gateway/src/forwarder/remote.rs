//! Publish and recover events signed by an external custodian.
use super::*;

impl Sender {
    pub(super) async fn remote_attempt(
        &self,
        remote: &crate::remote_signer::RemoteSigner,
        agent: nostr::PublicKey,
        message: &ClaimedMessage,
    ) -> ForwardOutcome {
        let started = std::time::Instant::now();
        let url = self.scheme.origin(&message.community_host, true);
        let stale = (self.now)() - message.signed_at >= RESTAMP_AFTER;
        // A pre-upgrade worker may have sent the locally constructed event and lost
        // its acknowledgement. Do not cross signing formats until that ID is absent.
        if stale || (message.attempts > 1 && message.signed_event.is_none()) {
            let ids = recovery_ids(agent, message);
            let filter = serde_json::json!({
                "authors": [agent], "ids": ids, "kinds": [9, 40003],
                "#h": [message.channel_id], "limit": 1
            });
            match remote.query(&url, agent, filter).await {
                Ok(Some(event)) if ids.contains(&event.id.to_hex()) => {
                    return self.submitted(
                        message,
                        event.id.to_hex(),
                        SubmitResult::Accepted,
                        started.elapsed().as_secs_f64(),
                    );
                }
                Ok(None) if !stale => {}
                Ok(None) => return self.restamp(message),
                _ => {
                    return self.retry_or_fail(
                        message,
                        None,
                        "could not check for an earlier send".into(),
                        None,
                    )
                }
            }
        }
        let event = match &message.signed_event {
            Some(event) => event.clone(),
            None => {
                let signed = match remote.sign_message(agent, message).await {
                    Ok(event) => event,
                    Err(e @ SignerError::Unconfigured(_)) => return failed(None, e.to_string()),
                    Err(e) => return self.retry_or_fail(message, None, e.to_string(), None),
                };
                // A new claimant can take over while the signer is responding.
                if !matches!(
                    self.store.save_signed_event(message, &signed).await,
                    Ok(true)
                ) {
                    return self.retry_or_fail(
                        message,
                        None,
                        "signed event could not be journaled under this claim".into(),
                        None,
                    );
                }
                signed
            }
        };
        let id = event.id.to_hex();
        let result = async {
            let mut session = remote.session(&url, agent).await?;
            session.send_event(event).await
        }
        .await;
        let outcome = match result {
            Ok(ok) if ok.accepted || ok.message.starts_with("duplicate:") => SubmitResult::Accepted,
            Ok(ok)
                if ok.message.starts_with("error:") || ok.message.starts_with("rate-limited:") =>
            {
                SubmitResult::Retry(ok.message)
            }
            Ok(ok) => SubmitResult::Rejected(ok.message),
            Err(_) => SubmitResult::Retry("relay session or publication unavailable".into()),
        };
        self.submitted(message, id, outcome, started.elapsed().as_secs_f64())
    }
}
